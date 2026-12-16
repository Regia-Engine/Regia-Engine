// SPDX-License-Identifier: MPL-2.0
//! Custom data assets (`#[derive(Asset)]`, `.data.ron`, spec 10 § 2.4) and net profiles
//! (`.netprofile.ron`, spec 72 § 8) through the cook, a pak and the asset server, with the sources
//! gone as in a shipped game (ADR-7232).
//!
//! `cargo test -p regia_asset_pipeline --test data_assets_and_net_profiles`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_asset::data_asset::{
    DATA_ASSET_TYPE_PATH, DataAssetFile, DataAssetLoader, DataAssets, ReflectAsset, RegisterDataAssetExt,
    data_asset_types,
};
use regia_asset::engine_source::EngineAssets;
use regia_asset::registry::{AssetRegistry, cache_registry_path};
use regia_asset::{AssetManifest, AssetServer, AssetServerSettings, cooked_cache_dir, current_platform};
use regia_asset_pipeline::{CookOptions, CookReport, cook_project, pack_cooked_directory};
use regia_net::profile_assets::{
    NET_PROFILE_TYPE_PATH, NetProfileAssets, apply_net_profile_assets, apply_profile_assets,
    builtin_profile_path, load_net_profile_assets, read_profile_assets, register_builtin_profile_files,
};
use regia_net::{NetProfile, NetProfiles, RelevanceShape};
use regia_test_utils::unique_temp_dir;

/// A game's data asset type.
#[derive(Reflect, Default, Debug, Clone, PartialEq, regia_macros::Asset)]
#[reflect(Asset, Default)]
struct WeaponStats {
    name: String,
    damage: u32,
    range_m: f32,
    tags: Vec<String>,
    falloff: Option<f32>,
}

const RIFLE: &str = r#"DataAsset(
    format_version: 1,
    type: "data_assets_and_net_profiles::WeaponStats",
    value: (
        name: "rifle",
        damage: 34,
        range_m: 120.5,
        tags: ["long", "loud"],
    ),
)"#;

const SNIPER: &str = r#"NetProfile(
    format_version: 1,
    priority: 2.5,
    relevance: Spatial(radius: 900.0, hysteresis: 0.1),
    position_step_m: Some(0.01),
)"#;

fn write(root: &Path, rel: &str, text: &str) {
    let file = root.join("assets").join(rel);
    std::fs::create_dir_all(file.parent().unwrap_or(&file)).unwrap_or_else(|e| panic!("dir: {e}"));
    std::fs::write(file, text).unwrap_or_else(|e| panic!("write: {e}"));
}

fn project(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = unique_temp_dir(tag);
    for (rel, text) in files {
        write(&root, rel, text);
    }
    root
}

fn cook(root: &Path) -> CookReport {
    cook_project(CookOptions::for_host(root.to_path_buf())).unwrap_or_else(|e| panic!("cook: {e}"))
}

/// The manifest of `root`'s cook: path -> type path.
fn manifest(root: &Path) -> BTreeMap<String, String> {
    let cache = cooked_cache_dir(root, &current_platform());
    AssetManifest::read_from_cache(&cache)
        .ok()
        .flatten()
        .map(|m| m.entries.into_iter().map(|e| (e.path, e.type_path)).collect())
        .unwrap_or_default()
}

/// Packs `root`'s cook and opens a server over a second root with only the pak.
fn shipped_server(root: &Path, tag: &str) -> AssetServer {
    let cache = cooked_cache_dir(root, &current_platform());
    let content = root.join("content");
    pack_cooked_directory(&cache, &content, &BTreeMap::new(), true).unwrap_or_else(|e| panic!("pack: {e}"));
    let shipped = unique_temp_dir(tag);
    AssetServer::open(AssetServerSettings {
        project_root: shipped,
        platform: current_platform(),
        content_dir: Some(content),
    })
    .unwrap_or_else(|e| panic!("open: {e}"))
}

#[test]
fn a_data_asset_cooks_ships_in_a_pak_and_loads_as_its_type() {
    let root = project(
        "data-asset-cook",
        &[
            ("weapons/rifle.data.ron", RIFLE),
            (
                "weapons/broken.data.ron",
                "DataAsset(format_version: 1, value: ())",
            ),
            (
                "weapons/future.data.ron",
                "DataAsset(format_version: 9, type: \"x\", value: ())",
            ),
        ],
    );
    let report = cook(&root);
    let errors: BTreeMap<String, String> = report
        .errors
        .iter()
        .map(|(p, e)| (p.replace('\\', "/"), e.clone()))
        .collect();
    assert!(
        !errors.keys().any(|p| p.ends_with("weapons/rifle.data.ron")),
        "the rifle cooks: {errors:?}"
    );
    for bad in ["weapons/broken.data.ron", "weapons/future.data.ron"] {
        assert!(
            errors.keys().any(|p| p.ends_with(bad)),
            "{bad} fails the cook: {errors:?}"
        );
    }
    let cooked = manifest(&root);
    assert_eq!(
        cooked.get("assets/weapons/rifle.data.ron").map(String::as_str),
        Some(DATA_ASSET_TYPE_PATH),
        "{cooked:?}"
    );

    // The asset registry knows the kind and the value's type without the game's code.
    let cache = cooked_cache_dir(&root, &current_platform());
    let registry = AssetRegistry::read_from(&cache_registry_path(&cache))
        .unwrap_or_else(|e| panic!("registry: {e}"))
        .unwrap_or_else(|| panic!("a cook wrote one"));
    let entry = registry
        .by_path("assets/weapons/rifle.data.ron")
        .unwrap_or_else(|| panic!("no registry entry"));
    assert_eq!(entry.tags.get("kind").map(String::as_str), Some("data_asset"));
    assert_eq!(
        entry.tags.get("type").map(String::as_str),
        Some("data_assets_and_net_profiles::WeaponStats")
    );

    // A shipped game: the pak only.
    let mut app = App::new();
    app.register_data_asset::<WeaponStats>();
    let types = data_asset_types(&app.type_registry().read());
    assert_eq!(types, vec!["data_assets_and_net_profiles::WeaponStats"]);
    let mut server = shipped_server(&root, "data-asset-game");
    let mut assets = DataAssets::default();
    let registry = app.type_registry().read();
    let id = assets
        .load_path(&mut server, "assets/weapons/rifle.data.ron", &registry)
        .unwrap_or_else(|e| panic!("load: {e}"));
    let rifle = assets
        .get::<WeaponStats>(id)
        .unwrap_or_else(|| panic!("a WeaponStats"));
    assert_eq!(
        rifle,
        &WeaponStats {
            name: "rifle".into(),
            damage: 34,
            range_m: 120.5,
            tags: vec!["long".into(), "loud".into()],
            falloff: None,
        }
    );
    // ReflectAsset builds a default value for a tool that knows only the type path.
    let reflect_asset = registry
        .get_with_type_path("data_assets_and_net_profiles::WeaponStats")
        .and_then(|r| r.data::<ReflectAsset>())
        .unwrap_or_else(|| panic!("ReflectAsset registered"));
    let fresh = reflect_asset.default_value();
    let text = DataAssetFile::to_ron(fresh.as_partial_reflect(), &registry)
        .unwrap_or_else(|e| panic!("to_ron: {e}"));
    let back = DataAssetFile::parse(&text, &registry).unwrap_or_else(|e| panic!("parse: {e}"));
    assert_eq!(
        back.value.downcast_ref::<WeaponStats>(),
        Some(&WeaponStats::default())
    );
    // A path the manifest lacks is a load error, not a panic.
    let err = assets
        .load_path(&mut server, "assets/weapons/missing.data.ron", &registry)
        .map(|_| ())
        .expect_err("a path the manifest lacks is an error");
    assert_eq!(err.code(), "data_asset_load");
}

#[test]
fn net_profiles_come_from_engine_files_and_the_projects_pak() {
    let root = project(
        "netprofile-cook",
        &[
            ("net/profiles/sniper.netprofile.ron", SNIPER),
            ("net/profiles/bad.netprofile.ron", "NetProfile(priority: 0.0)"),
        ],
    );
    let report = cook(&root);
    assert!(
        report.errors.iter().any(
            |(p, e)| p.replace('\\', "/").ends_with("net/profiles/bad.netprofile.ron")
                && e.contains("priority")
        ),
        "an invalid profile fails the cook: {:?}",
        report.errors
    );
    let cooked = manifest(&root);
    assert_eq!(
        cooked
            .get("assets/net/profiles/sniper.netprofile.ron")
            .map(String::as_str),
        Some(NET_PROFILE_TYPE_PATH),
        "{cooked:?}"
    );

    let mut engine = EngineAssets::default();
    register_builtin_profile_files(&mut engine);
    assert!(engine.get(&builtin_profile_path("player")).is_some());
    let mut server = shipped_server(&root, "netprofile-game");
    let assets = read_profile_assets(&engine, Some(&mut server));
    assert!(assets.unreadable.is_empty(), "{:?}", assets.unreadable);
    let sources: Vec<(&str, &str)> = assets.files.iter().map(|f| (f.path.as_str(), f.source)).collect();
    assert!(
        sources.contains(&("engine://net/profiles/player.netprofile.ron", "engine")),
        "{sources:?}"
    );
    assert!(
        sources.contains(&("assets/net/profiles/sniper.netprofile.ron", "pak")),
        "{sources:?}"
    );

    // Built-ins equal to the code's change nothing; the project profile arrives.
    let mut profiles = NetProfiles::default();
    let generation = profiles.generation();
    let changed = apply_profile_assets(&assets, &mut profiles);
    assert_eq!(changed, 1, "only the project profile is new");
    assert!(profiles.generation() > generation);
    let sniper = profiles
        .get("assets/net/profiles/sniper.netprofile.ron")
        .unwrap_or_else(|| panic!("sniper loaded"));
    assert_eq!(sniper.priority, 2.5);
    assert_eq!(
        sniper.relevance,
        RelevanceShape::Spatial {
            radius: 900.0,
            hysteresis: 0.1
        }
    );
    assert_eq!(sniper.position_step_m, Some(0.01));
    assert_eq!(
        profiles.get("player"),
        regia_net::profile::builtin_profiles()
            .into_iter()
            .find(|(n, _)| *n == "player")
            .map(|(_, p)| p)
            .as_ref()
    );

    // The systems: Startup reads, PreUpdate applies once NetProfiles exists.
    let mut world = World::new();
    world.insert_resource(engine);
    world.insert_resource(server);
    load_net_profile_assets(&mut world);
    apply_net_profile_assets(&mut world);
    assert!(
        !world.resource::<NetProfileAssets>().applied,
        "no NetProfiles yet"
    );
    world.insert_resource(NetProfiles::default());
    apply_net_profile_assets(&mut world);
    assert!(world.resource::<NetProfileAssets>().applied);
    assert_eq!(
        world
            .resource::<NetProfiles>()
            .get("assets/net/profiles/sniper.netprofile.ron")
            .map(|p: &NetProfile| p.priority),
        Some(2.5)
    );
}

/// A data asset file the editor wrote before ADR-7257 (ADR-7234 envelope, v0 of this format).
const EDITOR_SHAPE_RIFLE: &str = r#"(
    format_version: 1,
    type_path: "data_assets_and_net_profiles::WeaponStats",
    value: (
        name: "old rifle",
        damage: 21,
    ),
)
"#;

#[test]
fn an_editor_shape_data_asset_cooks_through_the_migrator_and_loads_as_its_type() {
    let root = project(
        "data-asset-editor-shape",
        &[("weapons/old.data.ron", EDITOR_SHAPE_RIFLE)],
    );
    let report = cook(&root);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // The cooked text is the current envelope.
    let cache = cooked_cache_dir(&root, &current_platform());
    let registry_file = AssetRegistry::read_from(&cache_registry_path(&cache))
        .unwrap_or_else(|e| panic!("registry: {e}"))
        .unwrap_or_else(|| panic!("a cook wrote one"));
    let entry = registry_file
        .by_path("assets/weapons/old.data.ron")
        .unwrap_or_else(|| panic!("no registry entry"));
    assert_eq!(
        entry.tags.get("type").map(String::as_str),
        Some("data_assets_and_net_profiles::WeaponStats")
    );
    let mut app = App::new();
    app.register_data_asset::<WeaponStats>();
    let mut server = shipped_server(&root, "data-asset-editor-shape-game");
    let id = server
        .id_for_path("assets/weapons/old.data.ron")
        .unwrap_or_else(|| panic!("in the pak"));
    let (bytes, _) = server.read_cooked(id).unwrap_or_else(|e| panic!("read: {e}"));
    let text = regia_asset::data_asset::cooked_text(&bytes, DATA_ASSET_TYPE_PATH)
        .unwrap_or_else(|e| panic!("text: {e}"));
    assert!(
        text.starts_with("DataAsset("),
        "the pak holds the migrated text: {text}"
    );
    let registry = app.type_registry().read();
    let mut assets = DataAssets::default();
    let id = assets
        .load_path(&mut server, "assets/weapons/old.data.ron", &registry)
        .unwrap_or_else(|e| panic!("load: {e}"));
    assert_eq!(
        assets.get::<WeaponStats>(id),
        Some(&WeaponStats {
            name: "old rifle".into(),
            damage: 21,
            ..WeaponStats::default()
        })
    );
}

/// Data asset hot reload (ADR-7257): a running app with the asset plugin over a dev cook. The live
/// cooker's step is driven synchronously (the cook it runs and the messages it sends, no file
/// watcher), so the test counts update calls instead of waiting.
mod hot_reload {
    use super::*;

    use regia_asset::data_asset::DataAssetReloaded;
    use regia_asset::{AssetPlugin, AssetReloadInbox, AssetWatchStatus, ReloadMessage, WatchOutcome};
    use regia_asset_pipeline::{affected_sources, cook_sources, host_platform};

    /// Update calls within which a re-cooked data asset must show its new value.
    const MAX_UPDATES: usize = 3;

    #[derive(Resource, Default)]
    struct Seen(Vec<DataAssetReloaded>);

    fn collect(mut reader: MessageReader<DataAssetReloaded>, mut seen: ResMut<Seen>) {
        seen.0.extend(reader.read().cloned());
    }

    struct Harness {
        root: PathBuf,
        app: App,
        tx: std::sync::mpsc::Sender<ReloadMessage>,
    }

    impl Harness {
        fn new(rel: &str, text: &str) -> Self {
            let root = project("data-asset-hot-reload", &[(rel, text)]);
            let report = cook(&root);
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            let (tx, inbox) = AssetReloadInbox::channel();
            let mut app = App::new();
            app.add_plugins(MinimalPlugins);
            app.insert_resource(inbox);
            app.add_plugins(AssetPlugin {
                settings: AssetServerSettings {
                    project_root: root.clone(),
                    platform: host_platform().to_string(),
                    content_dir: None,
                },
            });
            app.register_data_asset::<WeaponStats>();
            app.init_resource::<Seen>().add_systems(Update, collect);
            app.update();
            Self { root, app, tx }
        }

        fn load(&mut self, path: &str) -> regia_asset::AssetId {
            let world = self.app.world_mut();
            let registry = world.resource::<AppTypeRegistry>().clone();
            world.resource_scope(|world, mut assets: Mut<DataAssets>| {
                let mut server = world.resource_mut::<AssetServer>();
                assets
                    .load_path(&mut server, path, &registry.read())
                    .unwrap_or_else(|e| panic!("load {path}: {e}"))
            })
        }

        fn damage(&self, id: regia_asset::AssetId) -> Option<u32> {
            self.app
                .world()
                .resource::<DataAssets>()
                .get::<WeaponStats>(id)
                .map(|w| w.damage)
        }

        /// Writes `text` to `rel` (tmp + rename), runs the live cooker's step for it, then updates
        /// the app until `done` holds; returns how many updates that took.
        fn edit(&mut self, rel: &str, text: &str, mut done: impl FnMut(&Self) -> bool) -> usize {
            let path = self.root.join("assets").join(rel);
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, text).unwrap_or_else(|e| panic!("write: {e}"));
            std::fs::rename(&tmp, &path).unwrap_or_else(|e| panic!("rename: {e}"));
            let assets_root = self.root.join("assets");
            let targets = affected_sources(&assets_root, host_platform(), std::slice::from_ref(&path));
            assert!(targets.contains(&path), "a .data.ron re-cooks live: {targets:?}");
            let results = cook_sources(&CookOptions::for_host(self.root.clone()), &targets)
                .unwrap_or_else(|e| panic!("cook: {e}"));
            // What the live cooker sends for a step.
            for result in results {
                if result.error.is_none() && !result.skipped {
                    for id in &result.ids {
                        self.tx
                            .send(ReloadMessage::Reload(*id))
                            .unwrap_or_else(|e| panic!("send: {e}"));
                    }
                }
                let outcome = match &result.error {
                    Some(err) => WatchOutcome::Error(err.clone()),
                    None => WatchOutcome::Reloaded,
                };
                let entry = regia_asset::WatchEntry {
                    path: result.rel_path.clone(),
                    kind: result.kind,
                    millis: 0,
                    outcome,
                };
                self.tx
                    .send(ReloadMessage::Status(entry))
                    .unwrap_or_else(|e| panic!("send: {e}"));
            }
            for n in 1..=MAX_UPDATES {
                self.app.update();
                if done(self) {
                    return n;
                }
            }
            panic!("{rel}: not done within {MAX_UPDATES} updates");
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn an_edited_data_asset_reloads_under_the_same_id_within_bounded_updates() {
        let mut h = Harness::new("weapons/rifle.data.ron", RIFLE);
        let id = h.load("assets/weapons/rifle.data.ron");
        assert_eq!(h.damage(id), Some(34));
        let edited = RIFLE.replace("damage: 34", "damage: 50");
        let updates = h.edit("weapons/rifle.data.ron", &edited, |h| h.damage(id) == Some(50));
        assert!(updates <= MAX_UPDATES);
        let assets = h.app.world().resource::<DataAssets>();
        assert_eq!(assets.generation(id), 1);
        assert_eq!(assets.last_error(id), None);
        let seen = &h.app.world().resource::<Seen>().0;
        assert_eq!(
            seen.iter().map(|r| (r.id, r.generation)).collect::<Vec<_>>(),
            vec![(id, 1)],
            "one DataAssetReloaded: {seen:?}"
        );
        assert_eq!(seen[0].type_path, "data_assets_and_net_profiles::WeaponStats");
    }

    #[test]
    fn a_broken_edit_keeps_the_old_value_and_reports_the_error() {
        let mut h = Harness::new("weapons/rifle.data.ron", RIFLE);
        let id = h.load("assets/weapons/rifle.data.ron");
        // The envelope is fine, so the cook passes and the reload decodes the value: it does not
        // fit the type.
        let wrong_value = RIFLE.replace("damage: 34", "damage: \"lots\"");
        h.edit("weapons/rifle.data.ron", &wrong_value, |h| {
            h.app.world().resource::<DataAssets>().last_error(id).is_some()
        });
        assert_eq!(h.damage(id), Some(34), "the old value stays");
        let assets = h.app.world().resource::<DataAssets>();
        assert_eq!(assets.generation(id), 0);
        let error = assets.last_error(id).unwrap_or_default().to_owned();
        assert!(
            error.starts_with("value of `data_assets_and_net_profiles::WeaponStats`"),
            "a value error: {error}"
        );
        let status = h.app.world().resource::<AssetWatchStatus>();
        assert!(
            status.recent.iter().any(|e| e.path.ends_with("rifle.data.ron")
                && matches!(&e.outcome, WatchOutcome::Error(m) if m.starts_with("data_asset_value"))),
            "{:?}",
            status.recent
        );
        assert!(h.app.world().resource::<Seen>().0.is_empty());

        // A broken envelope fails the cook: no reload is sent, the old value stays, the cook error
        // is in the watch status.
        h.edit(
            "weapons/rifle.data.ron",
            "DataAsset(format_version: 1, value: (",
            |h| {
                h.app
                    .world()
                    .resource::<AssetWatchStatus>()
                    .recent
                    .back()
                    .is_some_and(|e| {
                        matches!(e.outcome, WatchOutcome::Error(_)) && e.path.ends_with("rifle.data.ron")
                    })
            },
        );
        assert_eq!(h.damage(id), Some(34));

        // A good edit after the broken ones reloads and clears the error.
        let fixed = RIFLE.replace("damage: 34", "damage: 61");
        h.edit("weapons/rifle.data.ron", &fixed, |h| h.damage(id) == Some(61));
        assert_eq!(h.app.world().resource::<DataAssets>().last_error(id), None);
    }
}

/// `DataAssetLoader::load` decodes a `.data.ron` file whose type uses `#[derive(regia_macros::Asset)]`.
#[test]
fn data_asset_loader_loads_a_derived_asset_type() {
    let mut app = App::new();
    app.register_data_asset::<WeaponStats>();
    let registry = app.type_registry().read();
    let loaded = DataAssetLoader::load(RIFLE, &registry).unwrap_or_else(|e| panic!("load: {e}"));
    assert_eq!(loaded.type_path, WeaponStats::type_path());
    assert_eq!(
        loaded.value.downcast_ref::<WeaponStats>(),
        Some(&WeaponStats {
            name: "rifle".into(),
            damage: 34,
            range_m: 120.5,
            tags: vec!["long".into(), "loud".into()],
            falloff: None,
        })
    );
}
