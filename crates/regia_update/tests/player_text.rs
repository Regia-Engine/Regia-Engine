// SPDX-License-Identifier: MPL-2.0
//! Every line a player or server operator reads from the install side is one plain sentence that names the game
//! and carries no file-format field names or paths.
#![cfg(feature = "test-support")]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use regia_update::install::{Install, InstallLayout, Mode, mode};

const PRODUCT: &str = "Partner Game";
const FIELD_WORDS: &[&str] = &[
    "manifest",
    "min_launcher",
    "sha256",
    "journal",
    "had_old",
    "has_new",
    "src/",
    "https://",
    ".update",
    "staging",
    "unwrap",
];

fn layout() -> InstallLayout {
    InstallLayout::new(PRODUCT, "partner-game-launch", "partner-game")
}

fn scratch(label: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("regia-update-text-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
    dir
}

fn assert_one_sentence(line: &str) {
    assert!(line.ends_with('.'), "ends with a full stop: {line:?}");
    for inner in [". ", "! ", "? ", "\n", "\r", "\t"] {
        assert!(!line.contains(inner), "one sentence, one line: {line:?}");
    }
    assert!(line.contains(PRODUCT), "names the game: {line:?}");
    let lower = line.to_lowercase();
    for word in FIELD_WORDS {
        assert!(!lower.contains(word), "no field name {word:?}: {line:?}");
    }
    assert!(
        line.chars().next().is_some_and(char::is_uppercase),
        "starts a sentence: {line:?}"
    );
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn complete(root: &Path) {
    fs::create_dir_all(root.join("bin")).unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.join("VERSION"), "v0.1.0\n").unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.join(exe("partner-game-launch")), "launcher").unwrap_or_else(|err| panic!("{err}"));
    fs::write(root.join("bin").join(exe("partner-game")), "game").unwrap_or_else(|err| panic!("{err}"));
}

fn refusal(root: &Path, env: &[(&str, &str)]) -> String {
    let env = |name: &str| {
        env.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| OsString::from(value))
    };
    match mode(root, &layout(), &env) {
        Mode::CheckOnly(reason) => reason,
        Mode::Apply => panic!("{} applies with {:?}", root.display(), env("FLATPAK_ID")),
    }
}

#[test]
fn every_refusal_is_one_sentence_naming_the_game() {
    let dir = scratch("modes");
    let root = dir.join("partner-game");
    complete(&root);
    let mut lines = vec![
        refusal(&root, &[("FLATPAK_ID", "org.example.PartnerGame")]),
        refusal(&root, &[("SNAP", "/snap/partner-game/1")]),
        refusal(&root, &[("APPIMAGE", "/home/player/PartnerGame.AppImage")]),
    ];
    let steam = dir.join("steamapps/common/Partner Game");
    complete(&steam);
    lines.push(refusal(&steam, &[]));
    if cfg!(unix) {
        lines.push(refusal(Path::new("/usr/share/partner-game"), &[]));
    }
    lines.push(refusal(&dir.join("empty"), &[]));
    let managed = dir.join("managed");
    complete(&managed);
    fs::write(managed.join("UPDATES-MANAGED"), "").unwrap_or_else(|err| panic!("{err}"));
    lines.push(refusal(&managed, &[]));
    for line in &lines {
        assert_one_sentence(line);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn install_errors_are_one_sentence_naming_the_game() {
    let dir = scratch("errors");
    let root = dir.join("partner-game");
    complete(&root);
    let install = Install::new(&root, &layout());
    let err = install
        .roll_back()
        .err()
        .unwrap_or_else(|| panic!("nothing to roll back to"));
    assert_one_sentence(err.message());
    let bad_archive = dir.join("bad.archive");
    fs::write(&bad_archive, b"not an archive").unwrap_or_else(|err| panic!("{err}"));
    let err = install
        .stage(
            regia_update::ArchiveKind::TarGz,
            &bad_archive,
            &semver::Version::new(0, 2, 0),
        )
        .err()
        .unwrap_or_else(|| panic!("a broken archive stages"));
    assert_one_sentence(err.message());
    let _ = fs::remove_dir_all(&dir);
}
