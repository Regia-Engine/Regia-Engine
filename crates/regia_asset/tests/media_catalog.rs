// SPDX-License-Identifier: MPL-2.0
//! The media catalog (ADR-16868): scanning watched folders, finding missing media again, and the
//! path rules.

use std::path::PathBuf;

use regia_asset::media_catalog::{
    MEDIA_CATALOG_PATH, MatchBy, MediaCatalog, MediaCatalogError, RelinkReport, RelinkRequest, ScanReport,
    SidecarOutcome, forget_media, relink_project, scan_project,
};
use regia_asset::redirects::Redirects;
use regia_asset::{AssetId, MetaSidecar, meta_path_for};
use regia_test_utils::unique_temp_dir;

struct Project(PathBuf);

impl Project {
    fn new(tag: &str) -> Self {
        let root = unique_temp_dir(tag);
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        Self(root)
    }

    fn put(&self, path: &str, bytes: &[u8]) {
        let file = self.0.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("folder");
        std::fs::write(file, bytes).expect("write");
    }

    fn mv(&self, from: &str, to: &str) {
        let to = self.0.join(to);
        std::fs::create_dir_all(to.parent().expect("parent")).expect("folder");
        std::fs::rename(self.0.join(from), to).expect("rename");
    }

    fn rm(&self, path: &str) {
        std::fs::remove_file(self.0.join(path)).expect("remove");
    }

    fn text(&self, path: &str) -> String {
        std::fs::read_to_string(self.0.join(path)).expect("read")
    }

    fn scan(&self) -> (MediaCatalog, ScanReport) {
        scan_project(&self.0, None).expect("scan")
    }

    fn relink(&self) -> (MediaCatalog, RelinkReport) {
        relink_project(&self.0, &RelinkRequest::default()).expect("relink")
    }

    fn meta(&self, path: &str) -> AssetId {
        let id = AssetId::new_random();
        let text = MetaSidecar::new("texture", id).to_ron_string().expect("meta");
        std::fs::write(meta_path_for(&self.0.join(path)), text).expect("meta");
        id
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn missing(catalog: &MediaCatalog) -> Vec<&str> {
    catalog.missing().map(|(path, _)| path).collect()
}

/// Acceptance 1, first half: the moved file is found by its bytes, keeps its asset id, and the
/// project's references follow.
#[test]
fn a_moved_file_is_relinked_by_content_key() {
    let p = Project::new("media-moved");
    p.put("assets/a/rock.png", b"the rock");
    p.put("assets/a/tree.png", b"the tree");
    p.put(
        "assets/levels/one.scene.ron",
        b"(texture: \"assets/a/rock.png\")\n",
    );
    let id = p.meta("assets/a/rock.png");
    p.scan();
    p.mv("assets/a/rock.png", "assets/b/stone.png");

    let (catalog, report) = p.relink();
    assert_eq!(report.relinked.len(), 1, "{report:?}");
    let found = &report.relinked[0];
    assert_eq!(
        (found.from.as_str(), found.to.as_str()),
        ("assets/a/rock.png", "assets/b/stone.png")
    );
    assert_eq!(found.by, MatchBy::ContentKey);
    assert_eq!(found.sidecar, SidecarOutcome::Moved);
    assert_eq!(
        p.text("assets/levels/one.scene.ron"),
        "(texture: \"assets/b/stone.png\")\n"
    );
    let meta = std::fs::read(p.0.join("assets/b/stone.png.meta")).expect("meta moved");
    assert_eq!(MetaSidecar::from_ron(&meta).expect("meta").id, id);
    assert!(!p.0.join("assets/a/rock.png.meta").exists());
    let redirects = Redirects::load(&p.0).expect("redirects");
    let redirect = redirects.get("assets/a/rock.png").expect("redirect");
    assert_eq!((redirect.id, redirect.to.as_str()), (id, "assets/b/stone.png"));
    assert!(missing(&catalog).is_empty());
    assert_eq!(MediaCatalog::load(&p.0).expect("saved"), catalog);
}

/// Acceptance 1, second half: a copy with another name and other bytes is not the lost file, not
/// even at the same size.
#[test]
fn a_renamed_copy_with_another_content_key_is_not_relinked() {
    let p = Project::new("media-copy");
    p.put("assets/a/rock.png", b"the rock");
    p.scan();
    p.rm("assets/a/rock.png");
    p.put("assets/b/rock_copy.png", b"the r0ck");

    let (catalog, report) = p.relink();
    assert!(report.relinked.is_empty(), "{report:?}");
    assert_eq!(report.unmatched, ["assets/a/rock.png"]);
    assert_eq!(missing(&catalog), ["assets/a/rock.png"]);
    assert!(Redirects::load(&p.0).expect("redirects").is_empty());
}

#[test]
fn name_and_size_match_only_a_file_that_came_after_the_loss() {
    let p = Project::new("media-name-size");
    p.put("assets/a/albedo.tga", b"one image");
    p.put("assets/b/albedo.tga", b"two image");
    p.scan();
    p.rm("assets/a/albedo.tga");
    // The other folder's image has the same name and size but was there before.
    let (_, report) = p.relink();
    assert_eq!(report.unmatched, ["assets/a/albedo.tga"], "{report:?}");

    // Edited and moved: other bytes, same name and size, new since the loss.
    p.put("assets/c/albedo.tga", b"new image");
    let (catalog, report) = p.relink();
    assert_eq!(report.relinked.len(), 1, "{report:?}");
    assert_eq!(report.relinked[0].to, "assets/c/albedo.tga");
    assert_eq!(report.relinked[0].by, MatchBy::NameAndSize);
    assert!(
        catalog
            .iter()
            .all(|(_, media)| !media.missing && !media.after_loss)
    );
}

#[test]
fn content_key_wins_over_name_and_size() {
    let p = Project::new("media-order");
    p.put("assets/a/rock.png", b"the rock");
    p.scan();
    p.rm("assets/a/rock.png");
    p.put("assets/b/rock.png", b"new rock");
    p.put("assets/c/stone.png", b"the rock");
    let (_, report) = p.relink();
    assert_eq!(report.relinked.len(), 1, "{report:?}");
    assert_eq!(report.relinked[0].to, "assets/c/stone.png");
    assert_eq!(report.relinked[0].by, MatchBy::ContentKey);
}

#[test]
fn equal_candidates_are_reported_and_the_caller_chooses() {
    let p = Project::new("media-ambiguous");
    p.put("assets/a/rock.png", b"the rock");
    p.scan();
    p.rm("assets/a/rock.png");
    p.put("assets/b/one.png", b"the rock");
    p.put("assets/c/two.png", b"the rock");
    let (_, report) = p.relink();
    assert!(report.relinked.is_empty());
    assert_eq!(report.ambiguous.len(), 1);
    let candidates: Vec<&str> = report.ambiguous[0]
        .candidates
        .iter()
        .map(|c| c.path.as_str())
        .collect();
    assert_eq!(candidates, ["assets/b/one.png", "assets/c/two.png"]);

    let choose = |to: &str, dry_run: bool| RelinkRequest {
        path: Some("assets/a/rock.png".into()),
        to: Some(to.into()),
        dry_run,
    };
    let refused = relink_project(&p.0, &choose("assets/d/none.png", false)).expect_err("no such file");
    assert_eq!(refused.code(), "media_target_unknown");
    let before = p.text(MEDIA_CATALOG_PATH);
    let (_, dry) = relink_project(&p.0, &choose("assets/c/two.png", true)).expect("dry run");
    assert_eq!(dry.relinked.len(), 1);
    assert_eq!(p.text(MEDIA_CATALOG_PATH), before, "a dry run writes nothing");
    assert!(!Redirects::path_in(&p.0).exists());

    let (catalog, done) = relink_project(&p.0, &choose("assets/c/two.png", false)).expect("relink");
    assert_eq!(done.relinked[0].by, MatchBy::Chosen);
    assert!(missing(&catalog).is_empty());
}

#[test]
fn a_sidecar_at_the_new_file_is_never_replaced() {
    let p = Project::new("media-sidecars");
    p.put("assets/a/rock.png", b"the rock");
    p.meta("assets/a/rock.png");
    p.scan();
    p.mv("assets/a/rock.png", "assets/b/rock.png");
    let id = p.meta("assets/b/rock.png");
    let (_, report) = p.relink();
    assert_eq!(report.relinked[0].sidecar, SidecarOutcome::Both);
    let kept = std::fs::read(p.0.join("assets/b/rock.png.meta")).expect("meta");
    assert_eq!(MetaSidecar::from_ron(&kept).expect("meta").id, id);
    assert!(p.0.join("assets/a/rock.png.meta").exists());
}

#[test]
fn a_file_moved_back_by_hand_is_relinked_over_the_old_redirect() {
    let p = Project::new("media-back");
    p.put("assets/b/rock.png", b"the rock");
    p.put("assets/one.scene.ron", b"(texture: \"assets/b/rock.png\")\n");
    let mut redirects = Redirects::new();
    redirects.record_move("assets/a/rock.png", "assets/b/rock.png", AssetId::new_random());
    redirects.save(&p.0).expect("save");
    p.scan();
    p.mv("assets/b/rock.png", "assets/a/rock.png");
    let (_, report) = p.relink();
    assert_eq!(report.relinked.len(), 1, "{report:?}");
    assert_eq!(
        p.text("assets/one.scene.ron"),
        "(texture: \"assets/a/rock.png\")\n"
    );
}

/// Acceptance 2, on demand: scans add new files and mark removed ones missing.
#[test]
fn a_scan_adds_new_files_and_marks_removed_ones() {
    let p = Project::new("media-scan");
    p.put("assets/a.png", b"a");
    p.put("assets/notes.scene.ron", b"()");
    p.put("assets/.hidden/b.png", b"b");
    let (catalog, report) = p.scan();
    assert_eq!(report.added, ["assets/a.png"], "only media, no hidden folders");
    assert_eq!(catalog.folders().collect::<Vec<_>>(), ["assets"]);

    p.put("assets/deep/er/c.wav", b"c");
    p.rm("assets/a.png");
    let (catalog, report) = p.scan();
    assert_eq!(report.added, ["assets/deep/er/c.wav"]);
    assert_eq!(report.missing, ["assets/a.png"]);
    assert_eq!(missing(&catalog), ["assets/a.png"]);

    let saved = p.text(MEDIA_CATALOG_PATH);
    let (_, report) = p.scan();
    assert!(report.is_unchanged(), "{report:?}");
    assert_eq!(p.text(MEDIA_CATALOG_PATH), saved);

    p.put("assets/a.png", b"a");
    let (catalog, report) = p.scan();
    assert_eq!(report.returned, ["assets/a.png"]);
    assert!(missing(&catalog).is_empty());

    p.rm("assets/a.png");
    p.scan();
    let forgotten = forget_media(&p.0, "assets/a.png").expect("forget");
    assert_eq!(forgotten.len(), 1);
    assert_eq!(
        forget_media(&p.0, "assets/a.png").expect_err("gone").code(),
        "media_unknown"
    );
    assert_eq!(
        forget_media(&p.0, "assets/deep/er/c.wav")
            .expect_err("present")
            .code(),
        "media_not_missing"
    );
}

#[test]
fn only_watched_folders_are_scanned() {
    let p = Project::new("media-folders");
    p.put("assets/art/a.png", b"a");
    p.put("assets/sound/b.wav", b"b");
    let art = ["assets\\art/".to_string()];
    let (catalog, _) = scan_project(&p.0, Some(&art)).expect("scan");
    assert_eq!(catalog.folders().collect::<Vec<_>>(), ["assets/art"]);
    assert_eq!(
        catalog.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        ["assets/art/a.png"]
    );
    let sound = ["assets/sound".to_string()];
    let (catalog, report) = scan_project(&p.0, Some(&sound)).expect("scan");
    assert_eq!(
        catalog.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        ["assets/sound/b.wav"]
    );
    assert!(
        report.missing.is_empty(),
        "leaving a folder is not a loss: {report:?}"
    );
}

#[test]
fn a_move_made_in_the_editor_is_followed() {
    let p = Project::new("media-editor-move");
    p.put("assets/a.png", b"a");
    p.scan();
    p.mv("assets/a.png", "assets/b.png");
    let mut redirects = Redirects::new();
    redirects.record_move("assets/a.png", "assets/b.png", AssetId::new_random());
    redirects.save(&p.0).expect("save");
    let (catalog, report) = p.scan();
    assert_eq!(report.moved.len(), 1, "{report:?}");
    assert!(missing(&catalog).is_empty());
    assert_eq!(catalog.len(), 1);
}

fn catalog_with(path: &str, folder: &str) -> String {
    let key = "0".repeat(64);
    format!("(format_version: 1, folders: [{folder:?}], media: [(path: {path:?}, key: \"{key}\", size: 1)])")
}

/// Acceptance 3: a catalog that names a path the project path rules refuse is not used.
#[test]
fn a_catalog_path_that_fails_the_path_rules_is_refused() {
    let p = Project::new("media-paths");
    let good = catalog_with("assets/a.png", "assets");
    assert_eq!(
        MediaCatalog::from_ron_bytes(good.as_bytes()).expect("good").len(),
        1
    );
    for (path, reason) in [
        ("/etc/passwd.png", "path_absolute"),
        ("\\\\host\\share\\a.png", "path_absolute"),
        ("assets/../../a.png", "path_parent"),
        ("assets\\..\\a.png", "path_parent"),
        ("C:/a.png", "path_prefix"),
        ("assets/a.png:stream", "path_prefix"),
        ("assets/NUL.png", "path_device"),
        ("assets/a.png.", "path_trailing"),
        ("", "path_empty"),
        ("config/a.png", "path_outside_assets"),
    ] {
        for text in [catalog_with(path, "assets"), catalog_with("assets/a.png", path)] {
            p.put(MEDIA_CATALOG_PATH, text.as_bytes());
            let error = MediaCatalog::load(&p.0).expect_err(path);
            assert_eq!(error.code(), "media_path_refused", "{path}: {error}");
            assert_eq!(error.path_reason(), Some(reason), "{path}: {error}");
            assert!(scan_project(&p.0, None).is_err());
            assert_eq!(
                p.text(MEDIA_CATALOG_PATH),
                text,
                "a refused catalog is not rewritten"
            );
        }
    }
    p.rm(MEDIA_CATALOG_PATH);
    let folders = ["../other".to_string()];
    let error = scan_project(&p.0, Some(&folders)).expect_err("folder");
    assert_eq!(error.path_reason(), Some("path_parent"));
}

/// Acceptance 3 on disk: links that leave the project are reported, and nothing behind them is read.
#[cfg(unix)]
#[test]
fn links_out_of_the_project_are_refused() {
    use std::os::unix::fs::symlink;
    let outside = Project::new("media-outside");
    outside.put("secret.png", b"secret");
    let p = Project::new("media-links");
    p.put("assets/real.png", b"real");
    symlink(outside.0.join("secret.png"), p.0.join("assets/out.png")).expect("link");
    symlink(p.0.join("assets/real.png"), p.0.join("assets/in.png")).expect("link");
    symlink(&p.0, p.0.join("assets/cycle")).expect("link");
    let (catalog, report) = p.scan();
    assert_eq!(
        catalog.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        ["assets/in.png", "assets/real.png"]
    );
    assert_eq!(report.refused.len(), 1, "{report:?}");
    assert_eq!(report.refused[0].path, "assets/out.png");
    assert_eq!(report.refused[0].reason, "path_escapes");

    symlink(&outside.0, p.0.join("assets/away")).expect("link");
    let folders = ["assets/away".to_string()];
    let (catalog, report) = scan_project(&p.0, Some(&folders)).expect("scan");
    assert!(catalog.is_empty());
    assert_eq!(report.refused[0].reason, "path_escapes");
}

#[test]
fn catalogs_of_another_shape_are_refused() {
    let key = "0".repeat(64);
    let entry = format!("(path: \"assets/a.png\", key: \"{key}\", size: 1)");
    for text in [
        "(format_version: 2)".to_string(),
        "(folders: [])".to_string(),
        "(format_version: 1, extra: 1)".to_string(),
        "(format_version: 1, media: [(path: \"assets/a.png\", key: \"12\", size: 1)])".to_string(),
        format!("(format_version: 1, media: [{entry}, {entry}])"),
    ] {
        let error = MediaCatalog::from_ron_bytes(text.as_bytes()).expect_err(&text);
        assert!(matches!(error, MediaCatalogError::Invalid(_)), "{text}: {error}");
    }
    let good = MediaCatalog::from_ron_bytes(format!("(format_version: 1, media: [{entry}])").as_bytes())
        .expect("good");
    let bytes = good.to_ron_bytes().expect("write");
    assert_eq!(MediaCatalog::from_ron_bytes(&bytes).expect("again"), good);
}

/// Acceptance 2, watched: the catalog file follows the folder without a call.
#[cfg(all(feature = "dev-assets", not(target_os = "android")))]
#[test]
fn a_watched_folder_keeps_the_catalog_up_to_date() {
    use regia_asset::media_catalog::watch::{MediaWatchEvent, MediaWatcher};
    use std::time::Duration;

    let p = Project::new("media-watch");
    p.put("assets/a.png", b"a");
    p.scan();
    let elsewhere = Project::new("media-watch-source");
    elsewhere.put("pack/deep/c.png", b"c");

    let (tx, rx) = std::sync::mpsc::channel();
    let watcher = MediaWatcher::spawn(&p.0, tx).expect("watcher");
    // Waits for scans until the saved catalog is as expected; the limit only ends a hung run.
    let until = |what: &str, done: &dyn Fn(&MediaCatalog) -> bool| {
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(MediaWatchEvent::Scanned { .. }) => {
                    if done(&MediaCatalog::load(&p.0).expect("catalog")) {
                        return;
                    }
                }
                Ok(MediaWatchEvent::Failed(e)) => panic!("{what}: {e}"),
                Err(e) => panic!("{what}: {e}"),
            }
        }
    };
    let state = |catalog: &MediaCatalog, path: &str| catalog.get(path).map(|media| media.missing);
    until("first scan", &|c| state(c, "assets/a.png") == Some(false));
    p.put("assets/new/b.png", b"b");
    until("added file", &|c| state(c, "assets/new/b.png") == Some(false));
    p.rm("assets/a.png");
    until("removed file", &|c| state(c, "assets/a.png") == Some(true));
    std::fs::rename(elsewhere.0.join("pack"), p.0.join("assets/pack")).expect("move folder in");
    until("folder moved in", &|c| {
        state(c, "assets/pack/deep/c.png") == Some(false)
    });
    std::fs::rename(p.0.join("assets/pack"), elsewhere.0.join("pack")).expect("move folder out");
    until("folder moved out", &|c| {
        state(c, "assets/pack/deep/c.png") == Some(true)
    });
    drop(watcher);
}

#[test]
fn a_project_without_a_catalog_loads_empty() {
    let p = Project::new("media-none");
    assert!(MediaCatalog::load(&p.0).expect("empty").is_empty());
}
