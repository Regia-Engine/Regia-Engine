// SPDX-License-Identifier: MPL-2.0
//! Move/rename a project asset and keep references valid (spec 12 § 9, M11).

mod tests {
    use std::path::{Path, PathBuf};

    use regia_asset::meta_path_for;
    use regia_asset::project_ops::{
        MoveError, find_path_referencers, find_referencers, move_asset, rewrite_path_references,
    };
    use regia_asset::{AssetId, META_FORMAT_VERSION, MetaSidecar};

    #[cfg(any(unix, windows))]
    fn directory_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("directory symlink");
        #[cfg(windows)]
        {
            // `mklink` parses a `/` inside a path argument as the start of a switch
            // (`.../localized/fr` fails with `Invalid switch - "fr"`), so both paths are
            // rebuilt from their components, which joins them with `\`.
            let native = |path: &Path| path.components().collect::<PathBuf>();
            let output = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(native(link))
                .arg(native(target))
                .output()
                .expect("create directory junction");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn temp_project(tag: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(&format!("move-{tag}"));
        std::fs::create_dir_all(dir.join("assets")).expect("mkdir");
        dir
    }

    /// A source file plus its meta sidecar; returns the asset id.
    fn source_with_meta(root: &Path, rel: &str, importer: &str) -> AssetId {
        let full = root.join("assets").join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir parent");
        }
        std::fs::write(&full, b"asset").expect("write source");
        let id = AssetId::new_random();
        let meta = MetaSidecar {
            format_version: META_FORMAT_VERSION,
            id,
            importer: importer.to_string(),
            settings: None,
            sub_assets: Vec::new(),
            provenance: None,
        };
        std::fs::write(meta_path_for(&full), ron::to_string(&meta).expect("meta ron")).expect("write meta");
        id
    }

    #[test]
    fn rename_keeps_the_asset_id_and_fixes_path_references() {
        let root = temp_project("rename");
        let id = source_with_meta(&root, "textures/wood.png", "png");
        // A level references the texture by path; a material references it by guid (the form
        // saved instances store); a "mytextures" decoy must not be touched (whole-path rule).
        std::fs::write(
            root.join("assets/level.ron"),
            format!(
                "(name: \"level\",\n texture: \"textures/wood.png\",\n other: \"textures/redwood.png\",\n by_id: \"asset:{id}\",\n)"
            ),
        )
        .expect("write level");
        std::fs::write(root.join("assets/stuff.ron"), "mytextures/wood.png and more").expect("write stuff");

        let outcome = move_asset(&root, "textures/wood.png", "textures/oak.png").expect("move");

        assert_eq!(outcome.fixed_referencers, vec!["assets/level.ron".to_string()]);
        // Source and sidecar moved; the id is unchanged.
        assert!(!root.join("assets/textures/wood.png").exists());
        assert!(root.join("assets/textures/oak.png").exists());
        let meta = MetaSidecar::from_ron(
            &std::fs::read(meta_path_for(&root.join("assets/textures/oak.png"))).expect("meta"),
        )
        .expect("parse meta");
        assert_eq!(meta.id, id);
        // Path reference rewritten; decoys and the guid reference untouched.
        let level = std::fs::read_to_string(root.join("assets/level.ron")).expect("level");
        assert!(level.contains("texture: \"textures/oak.png\""), "{level}");
        assert!(level.contains("other: \"textures/redwood.png\""), "{level}");
        assert!(level.contains(&format!("by_id: \"asset:{id}\"")), "{level}");
        let stuff = std::fs::read_to_string(root.join("assets/stuff.ron")).expect("stuff");
        assert_eq!(stuff, "mytextures/wood.png and more");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn moving_a_directory_rewrites_references_under_it() {
        let root = temp_project("dir");
        source_with_meta(&root, "props/rock.prefab.ron", "prefab_ron");
        source_with_meta(&root, "props/stick.prefab.ron", "prefab_ron");
        std::fs::write(
            root.join("assets/map.ron"),
            "(rock: \"props/rock.prefab.ron\", stick: \"props/stick.prefab.ron\")",
        )
        .expect("write map");

        let outcome = move_asset(&root, "props", "models/props").expect("move dir");

        assert_eq!(outcome.fixed_referencers, vec!["assets/map.ron".to_string()]);
        assert!(root.join("assets/models/props/rock.prefab.ron").exists());
        assert!(root.join("assets/models/props/rock.prefab.ron.meta").exists());
        assert!(!root.join("assets/props").exists());
        let map = std::fs::read_to_string(root.join("assets/map.ron")).expect("map");
        assert!(map.contains("models/props/rock.prefab.ron"), "{map}");
        assert!(map.contains("models/props/stick.prefab.ron"), "{map}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_move_back_is_the_undo_and_restores_every_reference() {
        let root = temp_project("undo");
        let id = source_with_meta(&root, "a/thing.png", "png");
        std::fs::write(root.join("assets/use.ron"), "(texture: \"a/thing.png\")").expect("write user");

        move_asset(&root, "a/thing.png", "b/thing.png").expect("move");
        move_asset(&root, "b/thing.png", "a/thing.png").expect("undo move");

        assert!(root.join("assets/a/thing.png").exists());
        let meta = MetaSidecar::from_ron(
            &std::fs::read(meta_path_for(&root.join("assets/a/thing.png"))).expect("meta"),
        )
        .expect("parse meta");
        assert_eq!(meta.id, id, "the undo must not change the asset id");
        let user = std::fs::read_to_string(root.join("assets/use.ron")).expect("user");
        assert_eq!(user, "(texture: \"a/thing.png\")");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_refuses_a_missing_source_or_an_existing_destination() {
        let root = temp_project("refuse");
        source_with_meta(&root, "one.png", "png");
        source_with_meta(&root, "two.png", "png");

        assert!(matches!(
            move_asset(&root, "missing.png", "three.png"),
            Err(MoveError::SourceMissing(_))
        ));
        assert!(matches!(
            move_asset(&root, "one.png", "two.png"),
            Err(MoveError::DestinationExists(_))
        ));
        // A refused move changed nothing.
        assert!(root.join("assets/one.png").exists());
        assert!(root.join("assets/two.png").exists());
        assert!(!root.join("assets/three.png").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_refuses_paths_that_leave_assets() {
        let root = temp_project("invalid");
        source_with_meta(&root, "one.png", "png");

        for bad in ["../one.png", "a//b.png", "a/./b.png", "a\\b.png", "/abs.png", ""] {
            assert!(
                matches!(move_asset(&root, "one.png", bad), Err(MoveError::InvalidPath(_))),
                "{bad:?} must be rejected"
            );
        }
        assert!(root.join("assets/one.png").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rewrite_path_replaces_only_whole_path_mentions() {
        let rewritten = rewrite_path_references(
            "a \"props/rock.prefab.ron\" b redrock.prefab.ron c props/rock.prefab.ron.d e",
            "props/rock.prefab.ron",
            "props/stone.prefab.ron",
        )
        .expect("changed");
        assert_eq!(
            rewritten,
            "a \"props/stone.prefab.ron\" b redrock.prefab.ron c props/rock.prefab.ron.d e"
        );
        assert!(rewrite_path_references("nothing here", "a.png", "b.png").is_none());
        assert!(rewrite_path_references("a.png", "a.png", "a.png").is_none());
    }

    /// `/` is a path character, so renaming `assets/rock.glb` must not rewrite
    /// `props/rock.glb`, a different file that happens to end with the same name.
    #[test]
    fn rename_leaves_a_same_named_file_in_another_folder_alone() {
        let root = temp_project("same-name");
        source_with_meta(&root, "rock.glb", "gltf");
        source_with_meta(&root, "props/rock.glb", "gltf");
        std::fs::write(
            root.join("assets/map.ron"),
            "(a: \"props/rock.glb\", b: \"rock.glb\", c: \"assets/rock.glb\", d: \"assets/props/rock.glb\")",
        )
        .expect("write map");

        assert_eq!(
            rewrite_path_references("(a: \"props/rock.glb\")", "rock.glb", "stone.glb"),
            None,
            "props/rock.glb is not a mention of rock.glb"
        );
        let outcome = move_asset(&root, "rock.glb", "stone.glb").expect("move");

        assert_eq!(outcome.fixed_referencers, vec!["assets/map.ron".to_string()]);
        let map = std::fs::read_to_string(root.join("assets/map.ron")).expect("map");
        assert_eq!(
            map,
            "(a: \"props/rock.glb\", b: \"stone.glb\", c: \"assets/stone.glb\", d: \"assets/props/rock.glb\")"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Moving a folder rewrites paths under it, never a RON field name or a plain
    /// string that only equals the folder name.
    #[test]
    fn moving_a_folder_leaves_field_names_and_tag_strings_alone() {
        let root = temp_project("field-names");
        source_with_meta(&root, "props/rock.glb", "gltf");
        std::fs::write(
            root.join("assets/map.ron"),
            "(props: [], tag: \"props\", mesh: \"props/rock.glb\", full: \"assets/props/rock.glb\", dir: \"assets/props\")",
        )
        .expect("write map");
        std::fs::write(
            root.join("assets/settings.ron"),
            "(props: [1, 2], kind: \"props\")",
        )
        .expect("write settings");

        assert_eq!(
            find_referencers(&root, "assets/props"),
            vec!["assets/map.ron".to_string()],
            "a field or tag named like the folder is not a referencer"
        );
        let outcome = move_asset(&root, "props", "models").expect("move dir");

        assert_eq!(outcome.fixed_referencers, vec!["assets/map.ron".to_string()]);
        let map = std::fs::read_to_string(root.join("assets/map.ron")).expect("map");
        assert_eq!(
            map,
            "(props: [], tag: \"props\", mesh: \"models/rock.glb\", full: \"assets/models/rock.glb\", dir: \"assets/models\")"
        );
        let settings = std::fs::read_to_string(root.join("assets/settings.ron")).expect("settings");
        assert_eq!(settings, "(props: [1, 2], kind: \"props\")");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Moving a folder into itself is refused up front and changes nothing (it used to
    /// rewrite the referencers, then fail the rename and leave them pointing at nothing).
    #[test]
    fn moving_a_folder_into_itself_is_refused_and_changes_nothing() {
        let root = temp_project("into-itself");
        source_with_meta(&root, "props/rock.glb", "gltf");
        std::fs::write(root.join("assets/map.ron"), "(mesh: \"props/rock.glb\")").expect("write map");

        let result = move_asset(&root, "props", "props/sub");

        assert!(matches!(result, Err(MoveError::InvalidPath(_))), "{result:?}");
        assert!(root.join("assets/props/rock.glb").is_file());
        assert_eq!(
            std::fs::read_to_string(root.join("assets/map.ron")).expect("map"),
            "(mesh: \"props/rock.glb\")"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A destination whose `.meta` sidecar is taken is refused before anything
    /// changes (the sidecar rename used to fail after the source had moved, leaving it behind).
    #[test]
    fn a_taken_sidecar_destination_is_refused_before_anything_changes() {
        let root = temp_project("meta-taken");
        let id = source_with_meta(&root, "rock.glb", "gltf");
        std::fs::write(root.join("assets/map.ron"), "(mesh: \"rock.glb\")").expect("write map");
        // Something already sits where the moved sidecar would go.
        std::fs::create_dir_all(root.join("assets/stone.glb.meta/keep")).expect("blocker");

        let result = move_asset(&root, "rock.glb", "stone.glb");

        assert!(
            matches!(result, Err(MoveError::DestinationExists(_))),
            "{result:?}"
        );
        assert!(root.join("assets/rock.glb").is_file(), "the source stays");
        assert!(!root.join("assets/stone.glb").exists());
        let meta = MetaSidecar::from_ron(
            &std::fs::read(meta_path_for(&root.join("assets/rock.glb"))).expect("meta"),
        )
        .expect("parse meta");
        assert_eq!(meta.id, id, "the sidecar stays with the source");
        assert_eq!(
            std::fs::read_to_string(root.join("assets/map.ron")).expect("map"),
            "(mesh: \"rock.glb\")"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// When the rename itself fails (here: a read-only destination folder), the
    /// referencer rewrites are rolled back, so the move is all-or-nothing.
    #[cfg(unix)]
    #[test]
    fn a_failed_rename_rolls_back_the_reference_rewrites() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_project("rollback");
        source_with_meta(&root, "props/rock.glb", "gltf");
        let level = "(mesh: \"props/rock.glb\", other: \"assets/props/rock.glb\")";
        std::fs::write(root.join("assets/map.ron"), level).expect("write map");
        let locked = root.join("assets/locked");
        std::fs::create_dir_all(&locked).expect("locked dir");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        // A privileged user (root in a container) can write anyway; then the rename cannot fail.
        let probe = locked.join("probe");
        if std::fs::write(&probe, b"x").is_ok() {
            let _ = std::fs::remove_file(&probe);
            eprintln!("skipped: this user can write into a read-only folder");
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        let result = move_asset(&root, "props/rock.glb", "locked/rock.glb");

        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
        assert!(matches!(result, Err(MoveError::Io { .. })), "{result:?}");
        assert!(root.join("assets/props/rock.glb").is_file(), "the source stays");
        assert!(
            root.join("assets/props/rock.glb.meta").is_file(),
            "the sidecar stays"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("assets/map.ron")).expect("map"),
            level,
            "the referencer rewrite is rolled back"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The referencer walk does not follow a symlinked folder, so a move never
    /// rewrites a `.ron` file outside the project (or loops on a link cycle).
    #[cfg(unix)]
    #[test]
    fn the_referencer_walk_does_not_follow_symlinked_folders() {
        let root = temp_project("symlink-walk");
        let outside = regia_test_utils::unique_temp_dir("move-symlink-outside");
        source_with_meta(&root, "rock.glb", "gltf");
        std::fs::write(outside.join("elsewhere.ron"), "(mesh: \"rock.glb\")").expect("outside ron");
        std::os::unix::fs::symlink(&outside, root.join("assets/linked")).expect("dir link");
        std::os::unix::fs::symlink(root.join("assets"), root.join("assets/loop")).expect("loop link");

        assert!(find_referencers(&root, "assets/rock.glb").is_empty());
        let outcome = move_asset(&root, "rock.glb", "stone.glb").expect("move");

        assert!(
            outcome.fixed_referencers.is_empty(),
            "{:?}",
            outcome.fixed_referencers
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("elsewhere.ron")).expect("outside ron"),
            "(mesh: \"rock.glb\")",
            "a file outside the project is never rewritten"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// A case-only rename (`Rock.png` to `rock.png`) is a rename, not a taken
    /// destination, on case-insensitive file systems (Windows, macOS) too. On a case-sensitive
    /// file system this passes without the case-only rule as well; the Mac and Windows
    /// runs exercise it.
    #[test]
    fn a_case_only_rename_is_allowed() {
        let root = temp_project("case-only");
        let id = source_with_meta(&root, "Rock.png", "png");
        std::fs::write(root.join("assets/map.ron"), "(texture: \"Rock.png\")").expect("write map");

        let outcome = move_asset(&root, "Rock.png", "rock.png").expect("case-only rename");

        assert_eq!(outcome.fixed_referencers, vec!["assets/map.ron".to_string()]);
        let names: Vec<String> = std::fs::read_dir(root.join("assets"))
            .expect("list")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"rock.png".to_string()), "{names:?}");
        assert!(!names.contains(&"Rock.png".to_string()), "{names:?}");
        assert!(names.contains(&"rock.png.meta".to_string()), "{names:?}");
        let meta = MetaSidecar::from_ron(
            &std::fs::read(meta_path_for(&root.join("assets/rock.png"))).expect("meta"),
        )
        .expect("parse meta");
        assert_eq!(meta.id, id);
        assert_eq!(
            std::fs::read_to_string(root.join("assets/map.ron")).expect("map"),
            "(texture: \"rock.png\")"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The rewrite only edits string literals: comments, char literals and escaped quotes do not
    /// confuse the scan, and a comment that names the path is left as written.
    #[test]
    fn rewrite_edits_string_literals_only() {
        let text = "// it's \"rock.glb\" in a comment\n(c: '\"', a: \"rock.glb\", /* \"rock.glb\" */ b: \"say \\\"rock.glb\\\"\", d: r#\"rock.glb\"#)";
        let rewritten = rewrite_path_references(text, "rock.glb", "stone.glb").expect("changed");
        assert_eq!(
            rewritten,
            "// it's \"rock.glb\" in a comment\n(c: '\"', a: \"stone.glb\", /* \"rock.glb\" */ b: \"say \\\"rock.glb\\\"\", d: r#\"stone.glb\"#)"
        );
    }

    /// `find_path_referencers` lists path mentions only; `find_referencers` adds `asset:<guid>`
    /// mentions of the `.meta` id (the merge seam with agent-asset-methods' `editor.move_asset`).
    #[test]
    fn path_referencers_leave_out_id_only_references() {
        let root = temp_project("path-referencers");
        let id = source_with_meta(&root, "rock.glb", "gltf");
        std::fs::write(root.join("assets/by_path.ron"), "(mesh: \"rock.glb\")").expect("by path");
        std::fs::write(root.join("assets/by_id.ron"), format!("(mesh: \"asset:{id}\")")).expect("by id");

        assert_eq!(
            find_referencers(&root, "assets/rock.glb"),
            vec!["assets/by_id.ron".to_string(), "assets/by_path.ron".to_string()]
        );
        assert_eq!(
            find_path_referencers(&root, "assets/rock.glb"),
            vec!["assets/by_path.ron".to_string()]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// LOC-01: localized variants (`localized/<L>/<rel>`) move with their base, keep their
    /// sidecars, have their path references rewritten, and move back on the reverse move (undo).
    #[test]
    fn localized_variants_follow_their_base_on_move() {
        let root = temp_project("variants-follow");
        source_with_meta(&root, "ui/sign.png", "png");
        let fr_id = source_with_meta(&root, "localized/fr/ui/sign.png", "png");
        source_with_meta(&root, "localized/de/ui/sign.png", "png");
        // A locale folder without a variant of this asset is left alone.
        source_with_meta(&root, "localized/ja/ui/other.png", "png");
        std::fs::write(
            root.join("assets/menu.ron"),
            "(art: \"ui/sign.png\", fr_art: \"localized/fr/ui/sign.png\")",
        )
        .expect("write menu");

        move_asset(&root, "assets/ui/sign.png", "assets/art/board.png").expect("move");

        let a = root.join("assets");
        assert!(a.join("art/board.png").exists());
        for locale in ["fr", "de"] {
            assert!(
                !a.join(format!("localized/{locale}/ui/sign.png")).exists(),
                "{locale} variant left behind"
            );
            let moved = a.join(format!("localized/{locale}/art/board.png"));
            assert!(moved.exists(), "{locale} variant did not follow");
            assert!(meta_path_for(&moved).exists(), "{locale} sidecar did not follow");
        }
        let fr_meta = MetaSidecar::from_ron(
            &std::fs::read(meta_path_for(&a.join("localized/fr/art/board.png"))).expect("fr meta"),
        )
        .expect("parse fr meta");
        assert_eq!(fr_meta.id, fr_id, "a variant keeps its id");
        assert!(a.join("localized/ja/ui/other.png").exists());
        assert!(
            !a.join("localized/ja/art").exists(),
            "no folder made for a locale without a variant"
        );
        let menu = std::fs::read_to_string(a.join("menu.ron")).expect("menu");
        assert_eq!(
            menu,
            "(art: \"art/board.png\", fr_art: \"localized/fr/art/board.png\")"
        );

        // The reverse move (what undo runs) brings the variants back.
        move_asset(&root, "art/board.png", "ui/sign.png").expect("move back");
        assert!(a.join("localized/fr/ui/sign.png").exists());
        assert!(a.join("localized/de/ui/sign.png").exists());
        assert!(!a.join("localized/fr/art/board.png").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// LOC-01: a taken variant destination refuses the whole move before anything changes, and a
    /// variant moved on its own does not drag other locales along.
    #[test]
    fn localized_variant_conflicts_refuse_the_move() {
        let root = temp_project("variants-conflict");
        source_with_meta(&root, "ui/sign.png", "png");
        source_with_meta(&root, "localized/fr/ui/sign.png", "png");
        source_with_meta(&root, "localized/fr/ui/board.png", "png");
        source_with_meta(&root, "localized/de/ui/sign.png", "png");
        let a = root.join("assets");

        let err = move_asset(&root, "ui/sign.png", "ui/board.png").expect_err("variant place taken");
        assert!(
            matches!(&err, MoveError::DestinationExists(p) if p == "assets/localized/fr/ui/board.png"),
            "{err:?}"
        );
        assert!(a.join("ui/sign.png").exists(), "nothing moved");
        assert!(a.join("localized/de/ui/sign.png").exists(), "nothing moved");

        move_asset(&root, "localized/de/ui/sign.png", "localized/de/ui/plaque.png").expect("variant alone");
        assert!(a.join("localized/de/ui/plaque.png").exists());
        assert!(a.join("localized/fr/ui/sign.png").exists(), "other locales stay");
        assert!(a.join("ui/sign.png").exists(), "the base stays");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// LOC-01: `localized_variants` lists the variants of a base on disk, per locale.
    #[test]
    fn localized_variants_lists_variants_per_locale() {
        let root = temp_project("variants-list");
        source_with_meta(&root, "ui/sign.png", "png");
        source_with_meta(&root, "localized/fr/ui/sign.png", "png");
        source_with_meta(&root, "localized/de/ui/sign.png", "png");
        std::fs::create_dir_all(root.join("assets/localized/ja")).expect("ja");
        assert_eq!(
            regia_asset::project_ops::localized_variants(&root, "assets/ui/sign.png"),
            vec![
                ("de".to_string(), "assets/localized/de/ui/sign.png".to_string()),
                ("fr".to_string(), "assets/localized/fr/ui/sign.png".to_string()),
            ]
        );
        assert!(regia_asset::project_ops::localized_variants(&root, "localized/fr/ui/sign.png").is_empty());
        assert!(regia_asset::project_ops::localized_variants(&root, "../x").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn moving_a_folder_carries_variants_and_refuses_a_stale_variant_sidecar() {
        let root = temp_project("variants-folder-sidecar");
        source_with_meta(&root, "ui/sign.png", "png");
        let id = source_with_meta(&root, "localized/fr/ui/sign.png", "png");
        let assets = root.join("assets");
        std::fs::write(
            assets.join("menu.ron"),
            "(art: \"ui/sign.png\", translated: \"localized/fr/ui/sign.png\")",
        )
        .expect("references");
        std::fs::write(assets.join("localized/fr/art.meta"), "occupied").expect("stale sidecar");
        let error = move_asset(&root, "ui", "art").expect_err("sidecar conflict");
        assert!(
            matches!(error, MoveError::DestinationExists(path) if path == "assets/localized/fr/art.meta")
        );
        assert!(assets.join("ui/sign.png").exists());
        assert!(assets.join("localized/fr/ui/sign.png").exists());
        assert!(!assets.join("art").exists());
        assert_eq!(
            std::fs::read_to_string(assets.join("menu.ron")).expect("unchanged"),
            "(art: \"ui/sign.png\", translated: \"localized/fr/ui/sign.png\")"
        );

        std::fs::remove_file(assets.join("localized/fr/art.meta")).expect("remove conflict");
        move_asset(&root, "ui", "art").expect("folder move");
        assert!(!assets.join("localized/fr/ui").exists());
        let moved = assets.join("localized/fr/art/sign.png");
        assert!(moved.exists());
        let meta =
            MetaSidecar::from_ron(&std::fs::read(meta_path_for(&moved)).expect("sidecar")).expect("parse");
        assert_eq!(meta.id, id);
        assert_eq!(
            std::fs::read_to_string(assets.join("menu.ron")).expect("rewritten"),
            "(art: \"art/sign.png\", translated: \"localized/fr/art/sign.png\")"
        );
        move_asset(&root, "art", "ui").expect("undo folder move");
        assert!(assets.join("localized/fr/ui/sign.png").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn localized_variant_moves_refuse_symlinked_escapes_before_writing() {
        for source_escape in [true, false] {
            let root = temp_project("variants-symlink-project");
            let outside = temp_project("variants-symlink-outside");
            source_with_meta(&root, "ui/sign.png", "png");
            let assets = root.join("assets");
            std::fs::create_dir_all(assets.join("localized/fr")).expect("locale");
            let target = if source_escape {
                std::fs::write(outside.join("sign.png"), b"outside").expect("outside file");
                assets.join("localized/fr/ui")
            } else {
                source_with_meta(&root, "localized/fr/ui/sign.png", "png");
                assets.join("localized/fr/art")
            };
            directory_link(&outside, &target);
            let error = move_asset(&root, "ui/sign.png", "art/board.png").expect_err("refuse escape");
            assert!(matches!(error, MoveError::InvalidPath(_)), "{error:?}");
            assert!(assets.join("ui/sign.png").exists(), "base unchanged");
            assert!(!assets.join("art/board.png").exists());
            assert!(!outside.join("board.png").exists(), "no external write");
            if source_escape {
                assert_eq!(
                    std::fs::read(outside.join("sign.png")).expect("external unchanged"),
                    b"outside"
                );
            } else {
                assert!(
                    assets.join("localized/fr/ui/sign.png").exists(),
                    "variant unchanged"
                );
            }
            let _ = std::fs::remove_dir_all(root);
            let _ = std::fs::remove_dir_all(outside);
        }
    }

    #[test]
    fn fix_redirects_rewrites_in_project_references_and_keeps_the_table() {
        use regia_asset::project_ops::{FixedRedirectReference, fix_redirect_references};
        use regia_asset::redirects::Redirects;
        let root = temp_project("fix-redirects");
        let assets = root.join("assets");
        std::fs::create_dir_all(assets.join("props")).expect("props");
        std::fs::create_dir_all(assets.join("levels")).expect("levels");
        std::fs::write(assets.join("props/boulder.glb"), b"glb").expect("target");
        std::fs::write(assets.join("props/back.png"), b"png").expect("shadowing file");
        let scene = "(mesh: \"assets/old/rock.glb\", tex: \"old/back.png\", gone: \"old/lost.ogg\")\n";
        std::fs::write(assets.join("levels/one.scene.ron"), scene).expect("scene");
        let untouched = "(mesh: \"props/boulder.glb\")\n";
        std::fs::write(assets.join("levels/two.scene.ron"), untouched).expect("scene two");
        let mut table = Redirects::new();
        table.insert("assets/old/rock.glb", AssetId::NIL, "assets/props/boulder.glb");
        table.insert("assets/props/back.png", AssetId::NIL, "assets/props/bg.png");
        table.insert("assets/old/lost.ogg", AssetId::NIL, "assets/sfx/lost.ogg");
        table.save(&root).expect("save table");
        let table_bytes = std::fs::read(Redirects::path_in(&root)).expect("table bytes");

        let dry = fix_redirect_references(&root, true).expect("dry run");
        let expected = vec![FixedRedirectReference {
            file: "assets/levels/one.scene.ron".into(),
            from: "assets/old/rock.glb".into(),
            to: "assets/props/boulder.glb".into(),
        }];
        assert_eq!(dry.redirects, 3);
        assert_eq!(dry.rewritten, expected);
        assert_eq!(dry.shadowed, vec!["assets/props/back.png".to_string()]);
        assert_eq!(dry.missing_target, vec!["assets/old/lost.ogg".to_string()]);
        assert_eq!(
            std::fs::read_to_string(assets.join("levels/one.scene.ron")).expect("read"),
            scene,
            "a dry run writes nothing"
        );

        let done = fix_redirect_references(&root, false).expect("fix");
        assert_eq!(done, dry);
        assert_eq!(
            std::fs::read_to_string(assets.join("levels/one.scene.ron")).expect("read"),
            "(mesh: \"assets/props/boulder.glb\", tex: \"old/back.png\", gone: \"old/lost.ogg\")\n"
        );
        assert_eq!(
            std::fs::read_to_string(assets.join("levels/two.scene.ron")).expect("read two"),
            untouched
        );
        assert_eq!(
            std::fs::read(Redirects::path_in(&root)).expect("table after"),
            table_bytes,
            "the table is kept for references outside the project"
        );
        let again = fix_redirect_references(&root, false).expect("second run");
        assert!(again.rewritten.is_empty(), "{again:?}");

        std::fs::write(Redirects::path_in(&root), b"(format_version: 1, redirects: [").expect("corrupt");
        assert!(fix_redirect_references(&root, true).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
