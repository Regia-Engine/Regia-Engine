// SPDX-License-Identifier: MPL-2.0
//! Install folder tests: swap, crash recovery after every rename, probation failure, stale entries, rename retry,
//! the lock and every mode refusal.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

use super::*;

/// A temporary folder removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("regia-update-install-{label}-{}-{n}", std::process::id()));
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

fn layout() -> InstallLayout {
    let mut layout = InstallLayout::new("Partner Game", "partner-game-launch", "partner-game");
    layout.keep = vec!["saves".to_owned()];
    layout
}

fn v(text: &str) -> Version {
    parse_version(text).unwrap_or_else(|| panic!("{text}"))
}

fn game_rel() -> String {
    format!("bin/{}", layout().game_file())
}

fn write(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).unwrap_or_else(|err| panic!("{err}"));
    }
    fs::write(path, text).unwrap_or_else(|err| panic!("{err}"));
}

/// A fake install of `version` at `root`, with an entry the next version drops (`OLD-NOTES.txt`) and a kept
/// user folder (`saves`).
fn fake_install(root: &Path, version: &str) {
    write(&root.join("VERSION"), &format!("v{version}\n"));
    write(
        &root.join(layout().launcher_file()),
        &format!("launcher {version}"),
    );
    write(&root.join(game_rel()), &format!("game {version}"));
    write(&root.join("README.txt"), "old readme");
    write(&root.join("OLD-NOTES.txt"), "old notes");
    write(&root.join("saves/slot1"), "progress");
}

fn release_tarball(version: &str) -> Vec<u8> {
    let top = format!("partner-game-v{version}-linux-x86_64");
    let entries = [
        (format!("{top}/VERSION"), format!("v{version}\n")),
        (
            format!("{top}/{}", layout().launcher_file()),
            format!("launcher {version}"),
        ),
        (format!("{top}/{}", game_rel()), format!("game {version}")),
        (format!("{top}/README.txt"), "new readme".to_owned()),
        (format!("{top}/NEW-FILE.txt"), "new".to_owned()),
    ];
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    for (name, text) in &entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o755);
        header.set_mtime(0);
        builder
            .append_data(&mut header, name, text.as_bytes())
            .unwrap_or_else(|err| panic!("{err}"));
    }
    let gz = builder.into_inner().unwrap_or_else(|err| panic!("{err}"));
    gz.finish().unwrap_or_else(|err| panic!("{err}"))
}

fn staged(install: &Install, scratch: &Scratch, version: &str) {
    let archive = scratch.0.join(format!("{version}.tar.gz"));
    fs::write(&archive, release_tarball(version)).unwrap_or_else(|err| panic!("{err}"));
    install
        .stage(ArchiveKind::TarGz, &archive, &v(version))
        .unwrap_or_else(|err| panic!("{err:?}"));
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// Every file under `root` outside the work folder, with its contents.
fn snapshot(root: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if rel == ".update" {
                continue;
            }
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(rel, read(path));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn setup(label: &str) -> (Scratch, PathBuf, Install) {
    let s = Scratch::new(label);
    let root = s.0.join("partner-game");
    fake_install(&root, "0.1.0");
    let install = Install::new(&root, &layout());
    staged(&install, &s, "0.2.0");
    (s, root, install)
}

#[test]
fn layout_defaults_are_generic_and_names_are_the_game_s() {
    let default = InstallLayout::default();
    assert_eq!(default.version_file, "VERSION");
    assert_eq!(default.managed_marker, "UPDATES-MANAGED");
    assert_eq!(default.work_dir, ".update");
    assert_eq!(default.bin_dir.as_deref(), Some("bin"));
    assert!(default.launcher.is_empty() && default.game.is_empty() && default.product.is_empty());
    assert!(default.validate().is_err(), "a layout without names is refused");
    assert_eq!(layout().validate(), Ok(()));
    let mut bad = layout();
    bad.launcher = "../escape".to_owned();
    assert!(bad.validate().is_err());
    let exe = std::env::consts::EXE_SUFFIX;
    assert_eq!(layout().launcher_file(), format!("partner-game-launch{exe}"));
}

#[test]
fn swap_then_confirm_installs_the_new_version_and_keeps_the_old() {
    let (_s, root, install) = setup("swap");
    install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(install.version(), Some(v("0.2.0")));
    assert_eq!(read(root.join(game_rel())), "game 0.2.0");
    assert_eq!(read(root.join("NEW-FILE.txt")), "new");
    assert_eq!(read(root.join("README.txt")), "new readme");
    assert_eq!(
        read(root.join("saves/slot1")),
        "progress",
        "a kept entry is never moved"
    );
    assert!(!root.join(".update/staging").exists());
    let journal = install.journal().unwrap_or_else(|| panic!("journal"));
    assert_eq!(journal.phase, Phase::Probation);
    let text = read(root.join(".update/journal.json"));
    assert!(text.contains("\"format\":1"), "{text}");
    assert!(!install.started());
    install.report_started().unwrap_or_else(|err| panic!("{err}"));
    assert!(install.started());
    install.confirm();
    assert!(install.journal().is_none());
    assert!(!install.started());
    assert_eq!(read(root.join(".update/previous").join(game_rel())), "game 0.1.0");
}

#[test]
fn a_stale_entry_is_removed_and_a_rollback_restores_it() {
    let (_s, root, install) = setup("stale");
    install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .unwrap_or_else(|err| panic!("{err:?}"));
    assert!(
        !root.join("OLD-NOTES.txt").exists(),
        "an entry the new version lacks is moved out"
    );
    assert_eq!(read(root.join(".update/previous/OLD-NOTES.txt")), "old notes");
    let journal = install.journal().unwrap_or_else(|| panic!("journal"));
    assert!(
        journal
            .entries
            .iter()
            .any(|m| m.name == "OLD-NOTES.txt" && m.had_old && !m.has_new)
    );
    assert!(!journal.entries.iter().any(|m| m.name == "saves"));
    install.roll_back().unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(
        read(root.join("OLD-NOTES.txt")),
        "old notes",
        "rollback restores the dropped entry"
    );
}

#[test]
fn roll_back_restores_the_old_version_and_marks_the_new_one_bad() {
    let (_s, root, install) = setup("rollback");
    let before = snapshot(&root);
    install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .unwrap_or_else(|err| panic!("{err:?}"));
    let journal = install.roll_back().unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(journal.to, v("0.2.0"));
    assert_eq!(snapshot(&root), before, "the old version is back exactly");
    assert_eq!(install.bad_version(), Some(v("0.2.0")));
    assert!(install.journal().is_none());
    install.tidy(None);
    assert!(!root.join(".update/failed").exists());
}

/// A power cut after any single rename of the swap: the next start puts the old version back exactly.
#[test]
fn a_crash_after_each_rename_recovers_the_old_version() {
    // Count the renames a whole swap makes.
    let total = {
        let (_s, _root, install) = setup("count");
        install
            .swap(&v("0.1.0"), &v("0.2.0"))
            .unwrap_or_else(|err| panic!("{err:?}"));
        install.hooks.renames.load(Ordering::SeqCst)
    };
    assert!(total >= 6, "{total} renames");
    for cut in 1..=total {
        let (_s, root, install) = setup("crash");
        let before = snapshot(&root);
        install.cut_after_renames(cut);
        assert!(
            install.swap(&v("0.1.0"), &v("0.2.0")).is_err(),
            "cut after rename {cut}"
        );
        assert_eq!(install.journal().map(|j| j.phase), Some(Phase::Swapping));
        // The next start is a new process: a fresh `Install` with no hooks.
        let next = Install::new(&root, &layout());
        let undone = next
            .recover()
            .unwrap_or_else(|| panic!("journal found after rename {cut}"));
        assert_eq!(undone.map(|j| j.to), Ok(v("0.2.0")));
        assert_eq!(
            snapshot(&root),
            before,
            "old version intact after a cut at rename {cut}"
        );
        assert!(next.journal().is_none());
        assert_eq!(next.version(), Some(v("0.1.0")));
    }
}

#[test]
fn a_panic_mid_swap_is_undone_at_the_next_start() {
    let (_s, root, install) = setup("panic");
    let before = snapshot(&root);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = install.swap_observed(&v("0.1.0"), &v("0.2.0"), &mut |name| {
            if name == "README.txt" {
                panic!("cut");
            }
        });
    }));
    assert!(result.is_err());
    assert!(install.recover().is_some_and(|r| r.is_ok()));
    assert_eq!(snapshot(&root), before);
}

#[test]
fn a_failed_probation_write_rolls_back() {
    let (_s, root, install) = setup("probation");
    let before = snapshot(&root);
    install.fail_probation_write(true);
    let err = install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .err()
        .unwrap_or_else(|| panic!("the swap reports the failed write"));
    assert!(err.message().contains("back on the version it had"), "{err:?}");
    assert_eq!(snapshot(&root), before, "the old version is back");
    assert!(install.journal().is_none());
    assert_eq!(install.version(), Some(v("0.1.0")));
}

#[test]
fn a_rename_that_fails_twice_then_succeeds_completes_the_swap() {
    let (_s, root, install) = setup("retry");
    install.fail_next_renames(2);
    install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(
        install.hooks.fail_renames.load(Ordering::SeqCst),
        0,
        "both injected failures were used"
    );
    assert_eq!(install.version(), Some(v("0.2.0")));
    assert_eq!(read(root.join(game_rel())), "game 0.2.0");
    assert_eq!(install.journal().map(|j| j.phase), Some(Phase::Probation));
}

#[test]
fn a_rename_that_keeps_failing_puts_the_old_version_back() {
    let (_s, root, install) = setup("retry-out");
    let before = snapshot(&root);
    install.fail_next_renames(RENAME_TRIES);
    let err = install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .err()
        .unwrap_or_else(|| panic!("five failures end the swap"));
    assert!(err.message().contains("back on the version it had"), "{err:?}");
    assert_eq!(snapshot(&root), before);
    assert!(install.journal().is_none());
}

/// When the undo of a failed swap fails too, the old entries are only in `previous/`: the journal that says so
/// stays, and the next start puts them back.
#[test]
fn a_failed_undo_keeps_the_journal_and_the_next_start_repairs_it() {
    for at_the_end in [false, true] {
        let (_s, root, install) = setup("undo-fails");
        let before = snapshot(&root);
        install.fail_probation_write(at_the_end);
        // The renames fail from the second entry on, or once the last one (`OLD-NOTES.txt`) is in place.
        let hook = install.clone();
        let mut moved = 0;
        let err = install
            .swap_observed(&v("0.1.0"), &v("0.2.0"), &mut |name| {
                moved += 1;
                if at_the_end && name == "OLD-NOTES.txt" {
                    hook.fail_next_renames(RENAME_TRIES);
                } else if !at_the_end && moved == 1 {
                    hook.fail_next_renames(2 * RENAME_TRIES);
                }
            })
            .err()
            .unwrap_or_else(|| panic!("the swap fails"));
        assert!(
            err.message().contains("could not finish updating or go back"),
            "{err:?}"
        );
        assert_ne!(snapshot(&root), before, "{at_the_end}: the undo did not finish");
        assert!(
            install.journal().is_some_and(|j| j.phase == Phase::Swapping),
            "{at_the_end}: the journal stays"
        );
        install.fail_next_renames(0);
        install.fail_probation_write(false);
        let next = Install::new(&root, &layout());
        assert!(next.recover().is_some_and(|done| done.is_ok()), "{at_the_end}");
        assert_eq!(snapshot(&root), before, "{at_the_end}");
        assert!(next.journal().is_none());
    }
}

#[test]
fn a_damaged_journal_is_set_aside_and_reported() {
    let (_s, root, install) = setup("damaged");
    write(&root.join(".update/journal.json"), "{not json");
    let err = install.recover().unwrap_or_else(|| panic!("reported"));
    assert!(err.is_err());
    assert!(root.join(".update/journal.json.bad").exists());
    assert!(install.recover().is_none(), "reported once");
}

/// A swap started over an unfinished one would clear the `previous/` folder that the unfinished one needs.
#[test]
fn a_swap_over_an_unfinished_one_is_refused() {
    for damaged in [false, true] {
        let (scratch, root, install) = setup("unfinished");
        staged(&install, &scratch, "0.2.0");
        install.cut_after_renames(2);
        assert!(install.swap(&v("0.1.0"), &v("0.2.0")).is_err(), "cut");
        if damaged {
            write(&root.join(".update/journal.json"), "{not json");
        }
        staged(&install, &scratch, "0.3.0");
        let kept = snapshot(&root.join(".update/previous"));
        let journal = read(root.join(".update/journal.json"));
        assert!(!kept.is_empty());
        assert!(install.swap(&v("0.1.0"), &v("0.3.0")).is_err(), "{damaged}");
        assert_eq!(snapshot(&root.join(".update/previous")), kept, "{damaged}");
        assert_eq!(read(root.join(".update/journal.json")), journal, "{damaged}");
    }
}

/// A journal that stays after a finished recovery would be recovered again at every start, so the caller must not
/// hear that the recovery is done: a server that restarts on it would never serve.
#[test]
fn a_recovery_whose_journal_stays_is_not_reported_as_done() {
    let (scratch, root, install) = setup("journal-stays");
    let before = snapshot(&root);
    staged(&install, &scratch, "0.2.0");
    install.cut_after_renames(2);
    assert!(install.swap(&v("0.1.0"), &v("0.2.0")).is_err(), "cut");
    install.fail_journal_removal(true);
    for _ in 0..2 {
        assert!(install.recover().is_some_and(|done| done.is_err()));
        assert_eq!(snapshot(&root), before);
    }
    install.fail_journal_removal(false);
    assert!(install.recover().is_some_and(|done| done.is_ok()));
    assert_eq!(snapshot(&root), before);

    staged(&install, &scratch, "0.2.0");
    install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .unwrap_or_else(|err| panic!("{err:?}"));
    install.fail_journal_removal(true);
    assert!(install.roll_back().is_err());
    assert_eq!(snapshot(&root), before);
}

#[test]
fn a_journal_from_a_newer_format_is_not_trusted() {
    let text = r#"{"format":2,"phase":"swapping","from":"0.1.0","to":"0.2.0","entries":[]}"#;
    assert!(parse_journal(text).is_none());
    let old = r#"{"phase":"probation","from":"0.1.0","to":"0.2.0","entries":[{"name":"a","had_old":true}]}"#;
    let journal = parse_journal(old).unwrap_or_else(|| panic!("a journal without format reads as format 1"));
    assert!(journal.entries[0].has_new);
    let escape = r#"{"format":1,"phase":"swapping","from":"0.1.0","to":"0.2.0","entries":[{"name":"../x","had_old":true}]}"#;
    assert!(parse_journal(escape).is_none());
}

#[test]
fn a_payload_of_another_version_or_without_the_game_is_refused() {
    let s = Scratch::new("payload");
    let root = s.0.join("partner-game");
    fake_install(&root, "0.1.0");
    let install = Install::new(&root, &layout());
    let archive = s.0.join("a.tar.gz");
    fs::write(&archive, release_tarball("0.3.0")).unwrap_or_else(|err| panic!("{err}"));
    let err = install
        .stage(ArchiveKind::TarGz, &archive, &v("0.2.0"))
        .err()
        .unwrap_or_else(|| panic!("refused"));
    assert!(err.detail().contains("0.3.0"), "{err:?}");
    assert!(!root.join(".update/staging").exists());
    let mut other = layout();
    other.game = "another-game".to_owned();
    let err = Install::new(&root, &other)
        .stage(ArchiveKind::TarGz, &archive, &v("0.3.0"))
        .err()
        .unwrap_or_else(|| panic!("refused"));
    assert_eq!(err.detail(), "no game executable");
}

/// An earlier update's `previous/` that cannot be cleared stops the swap before anything moves: a rollback would
/// otherwise put that older version's entries in place of the version installed now.
#[test]
fn a_previous_folder_that_cannot_be_cleared_stops_the_swap() {
    let (_s, root, install) = setup("leftovers");
    write(&root.join(".update/previous/VERSION"), "v0.0.9\n");
    write(&root.join(".update/previous").join(game_rel()), "game 0.0.9");
    let before = snapshot(&root);
    install.hooks.leftovers_stuck.store(true, Ordering::SeqCst);
    install.cut_after_renames(1);
    let err = install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .err()
        .unwrap_or_else(|| panic!("the swap is refused"));
    let next = Install::new(&root, &layout());
    let _ = next.recover();
    assert_eq!(snapshot(&root), before, "the installed version is untouched");
    assert_eq!(next.version(), Some(v("0.1.0")));
    assert!(err.message().contains("could not save its update"), "{err:?}");
    assert!(err.detail().contains("left from an earlier update"), "{err:?}");
    assert!(install.journal().is_none());
}

/// An unpack cut off by a power cut leaves `staging.unpacking` behind; the next stage still unpacks.
#[test]
fn a_cut_off_unpack_does_not_block_the_next_stage() {
    let s = Scratch::new("unpacking");
    let root = s.0.join("partner-game");
    fake_install(&root, "0.1.0");
    write(&root.join(".update/staging.unpacking/README.txt"), "half");
    let install = Install::new(&root, &layout());
    staged(&install, &s, "0.2.0");
    assert!(!root.join(".update/staging.unpacking").exists());
    assert_eq!(read(root.join(".update/staging/README.txt")), "new readme");
}

#[test]
fn swap_only_renames() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (_s, root, install) = setup("inode");
        let staged_game = root.join(".update/staging").join(game_rel());
        let inode = fs::metadata(&staged_game).map(|m| m.ino()).unwrap_or(0);
        install
            .swap(&v("0.1.0"), &v("0.2.0"))
            .unwrap_or_else(|err| panic!("{err:?}"));
        assert_eq!(
            fs::metadata(root.join(game_rel())).map(|m| m.ino()).ok(),
            Some(inode)
        );
    }
}

/// A second process's update step waits for the first one's and says so once. No sleeps: the waiting callback
/// signals the holder to let go.
#[test]
fn a_second_update_step_waits_for_the_first() {
    let s = Scratch::new("lock");
    let install = Install::new(&s.0, &layout());
    let first = install
        .lock(&mut || panic!("nobody else holds it"))
        .unwrap_or_else(|| panic!("held"));
    let (said_tx, said_rx) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        // Released only once the second step reported that it waits.
        let waited = said_rx.recv().is_ok();
        drop(first);
        waited
    });
    let mut said = 0;
    let second = Install::new(&s.0, &layout()).lock(&mut || {
        said += 1;
        let _ = said_tx.send(());
    });
    assert!(second.is_some(), "held after the first let go");
    assert_eq!(said, 1, "the wait is said once");
    assert!(holder.join().unwrap_or(false), "the holder saw the wait");
}

fn none(_: &str) -> Option<OsString> {
    None
}

fn complete(label: &str) -> (Scratch, PathBuf) {
    let s = Scratch::new(label);
    let root = s.0.join("partner-game");
    fake_install(&root, "0.1.0");
    (s, root)
}

fn refusal(mode: &Mode) -> &str {
    match mode {
        Mode::CheckOnly(text) => text,
        Mode::Apply => panic!("expected a refusal"),
    }
}

#[test]
fn a_complete_writable_folder_applies() {
    let (_s, root) = complete("apply");
    assert_eq!(mode(&root, &layout(), &none), Mode::Apply);
}

#[test]
fn mode_refuses_every_managed_install() {
    let l = layout();
    let (_s, root) = complete("refuse");
    let env_with = |key: &'static str| move |name: &str| (name == key).then(|| OsString::from("1"));
    for (key, word) in [
        ("FLATPAK_ID", "Flatpak"),
        ("SNAP", "Snap"),
        ("APPIMAGE", "AppImage"),
    ] {
        let text = refusal(&mode(&root, &l, &env_with(key))).to_owned();
        assert!(text.contains(word), "{key}: {text}");
    }
    let empty = |name: &str| (name == "SNAP").then(OsString::new);
    assert_eq!(mode(&root, &l, &empty), Mode::Apply, "an empty variable is unset");

    for steam in [
        "steamapps/common/partner-game",
        "SteamApps/Common/partner-game",
        "compatibilitytools.d/pg",
    ] {
        let s = Scratch::new("steam");
        let at = s.0.join(steam);
        fake_install(&at, "0.1.0");
        assert!(refusal(&mode(&at, &l, &none)).contains("Steam"), "{steam}");
    }
    #[cfg(unix)]
    {
        let s = Scratch::new("steam-link");
        let real = s.0.join("steamapps/common/partner-game");
        fake_install(&real, "0.1.0");
        let link = s.0.join("linked");
        std::os::unix::fs::symlink(&real, &link).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            refusal(&mode(&link, &l, &none)).contains("Steam"),
            "a link into Steam is Steam's"
        );
        for prefix in [
            "/usr/share/partner-game",
            "/opt/partner-game",
            "/nix/store/x",
            "/gnu/store/x",
            "/snap/pg/1",
        ] {
            assert!(
                refusal(&mode(Path::new(prefix), &l, &none)).contains("package manager"),
                "{prefix}"
            );
        }
        assert!(refusal(&mode(Path::new("/app/partner-game"), &l, &none)).contains("Flatpak"));
    }

    write(&root.join("UPDATES-MANAGED"), "");
    assert!(refusal(&mode(&root, &l, &none)).contains("Another program"));
    fs::remove_file(root.join("UPDATES-MANAGED")).unwrap_or_else(|err| panic!("{err}"));

    fs::remove_file(root.join("VERSION")).unwrap_or_else(|err| panic!("{err}"));
    assert!(refusal(&mode(&root, &l, &none)).contains("not a complete copy"));
    write(&root.join("VERSION"), "0.1.0\n");
    fs::remove_file(root.join(l.launcher_file())).unwrap_or_else(|err| panic!("{err}"));
    assert!(refusal(&mode(&root, &l, &none)).contains("not a complete copy"));
}

#[cfg(unix)]
#[test]
fn a_read_only_folder_is_check_only() {
    use std::os::unix::fs::PermissionsExt;
    let (_s, root) = complete("readonly");
    let set = |mode| fs::set_permissions(&root, fs::Permissions::from_mode(mode));
    set(0o555).unwrap_or_else(|err| panic!("{err}"));
    // Root ignores permission bits; the probe then succeeds and the rule cannot be seen.
    let probe = fs::write(root.join("probe"), b"x").is_err();
    let result = mode(&root, &layout(), &none);
    set(0o755).unwrap_or_else(|err| panic!("{err}"));
    if probe {
        assert!(refusal(&result).contains("cannot be written"), "{result:?}");
    }
}

#[test]
fn mobile_and_mac_bundle_rules_are_constant() {
    let product = "Partner Game";
    let android = platform::android_refusal(product);
    let ios = platform::ios_refusal(product);
    assert!(android.contains(product) && ios.contains(product));
    let bundle = Path::new("/Applications/Partner Game.app/Contents/MacOS");
    assert!(platform::macos_bundle_refusal(bundle, product).is_some_and(|t| t.contains(product)));
    assert!(platform::macos_bundle_refusal(Path::new("/Users/p/Games/partner-game"), product).is_none());
    assert!(
        platform::macos_bundle_refusal(Path::new("/Users/p/.app/x"), product).is_none(),
        "`.app` alone is not a bundle"
    );
    let here = platform::os_refusal(Path::new("/Users/p/Games/partner-game"), product);
    if cfg!(any(target_os = "android", target_os = "ios")) {
        assert!(here.is_some());
    } else {
        assert!(here.is_none());
    }
}

/// What the game writes at run time stays the player's, also when a release ships an entry of the same name.
#[test]
fn a_release_that_ships_a_kept_name_does_not_touch_the_player_s_data() {
    let (_s, root, install) = setup("keep-shipped");
    write(&install.staging().join("saves/readme.txt"), "shipped");
    install
        .swap(&v("0.1.0"), &v("0.2.0"))
        .unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(install.version(), Some(v("0.2.0")));
    assert_eq!(read(root.join("saves/slot1")), "progress");
    assert!(!root.join("saves/readme.txt").exists());
    assert!(!root.join(".update/previous/saves").exists());
    write(&root.join("saves/slot2"), "later");
    install.roll_back().unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(read(root.join("saves/slot1")), "progress");
    assert_eq!(read(root.join("saves/slot2")), "later");
}

/// A swap whose own rollback fails keeps the journal and the old files: the next start puts the old version back,
/// and a second update does not clear them away.
#[test]
fn a_failed_rollback_keeps_the_journal_for_the_next_start() {
    let (s, root, install) = setup("rollback-fails");
    let before = snapshot(&root);
    let mut moved = 0;
    let err = install
        .swap_observed(&v("0.1.0"), &v("0.2.0"), &mut |_| {
            moved += 1;
            if moved == 2 {
                // The third entry's move and the rollback's first move both use up their tries.
                install.fail_next_renames(2 * RENAME_TRIES);
            }
        })
        .err()
        .unwrap_or_else(|| panic!("the swap went through"));
    assert!(
        err.message().contains("or go back to the version it had"),
        "{err:?}"
    );
    assert_eq!(install.journal().map(|j| j.phase), Some(Phase::Swapping));
    staged(&install, &s, "0.2.0");
    assert!(
        install.swap(&v("0.1.0"), &v("0.2.0")).is_err(),
        "no swap over an unfinished one"
    );
    assert!(install.recover().is_some_and(|done| done.is_ok()));
    assert_eq!(snapshot(&root), before);
    assert!(install.journal().is_none());
}

#[test]
fn a_failed_rollback_after_a_failed_probation_write_keeps_the_journal() {
    let (_s, root, install) = setup("probation-rollback-fails");
    let before = snapshot(&root);
    let mut left = fs::read_dir(install.staging()).map_or(0, Iterator::count)
        + usize::from(root.join("OLD-NOTES.txt").exists());
    install.fail_probation_write(true);
    let err = install
        .swap_observed(&v("0.1.0"), &v("0.2.0"), &mut |_| {
            left -= 1;
            if left == 0 {
                install.fail_next_renames(RENAME_TRIES);
            }
        })
        .err()
        .unwrap_or_else(|| panic!("the swap went through"));
    assert!(
        err.message().contains("or go back to the version it had"),
        "{err:?}"
    );
    assert_eq!(install.journal().map(|j| j.phase), Some(Phase::Swapping));
    assert!(install.recover().is_some_and(|done| done.is_ok()));
    assert_eq!(snapshot(&root), before);
}
