// SPDX-License-Identifier: MPL-2.0
//! Asset path redirects (ADR-14445): a move records `old path -> asset` in
//! `assets/.redirects.ron`, and the asset server resolves an old path through it when the
//! manifest has no such path. A redirect never shadows a real asset.

use std::path::{Path, PathBuf};

use regia_asset::project_ops::move_asset;
use regia_asset::redirects::{REDIRECTS_FILE, Redirects};
use regia_asset::{
    AssetId, AssetLoadError, AssetLoader, AssetManifest, AssetServer, AssetServerSettings, AssetTypeTag,
    COOKED_FORMAT_VERSION, CookedHeader, LoadContext, META_FORMAT_VERSION, ManifestEntry, MetaSidecar,
    cooked_cache_dir, cooked_file_name, encode_cooked_file, meta_path_for, pack_importer_version,
};
use regia_core::id::TypePathHash;

const BLOB_TYPE: &str = "path_redirects_test::Blob";

struct Blob(String);

struct BlobLoader;

impl AssetLoader for BlobLoader {
    type Asset = Blob;

    fn type_tag(&self) -> AssetTypeTag {
        AssetTypeTag(TypePathHash::of(BLOB_TYPE))
    }

    fn load(&self, payload: &[u8], _ctx: &mut LoadContext<'_>) -> Result<Blob, AssetLoadError> {
        Ok(Blob(String::from_utf8_lossy(payload).into_owned()))
    }

    fn cpu_bytes(&self, asset: &Blob) -> u64 {
        asset.0.len() as u64
    }
}

struct Project {
    root: PathBuf,
    cache: PathBuf,
}

impl Project {
    fn new(tag: &str) -> Self {
        let root = regia_test_utils::unique_temp_dir(&format!("redirects-{tag}"));
        std::fs::create_dir_all(root.join("assets")).expect("assets dir");
        let cache = cooked_cache_dir(&root, "linux");
        std::fs::create_dir_all(&cache).expect("cache dir");
        Self { root, cache }
    }

    /// A source file with a `.meta` sidecar; returns the asset id.
    fn source(&self, rel: &str) -> AssetId {
        let full = self.root.join("assets").join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&full, b"source").expect("write source");
        let id = AssetId::new_random();
        let meta = MetaSidecar {
            format_version: META_FORMAT_VERSION,
            id,
            importer: "png".to_owned(),
            settings: None,
            sub_assets: Vec::new(),
            provenance: None,
        };
        std::fs::write(meta_path_for(&full), ron::to_string(&meta).expect("meta ron")).expect("write meta");
        id
    }

    /// The cook's output: one cooked blob per entry and the manifest naming them.
    fn cook(&self, entries: &[(&str, AssetId)]) {
        for (path, id) in entries {
            let payload = path.as_bytes();
            let header = CookedHeader {
                format_version: COOKED_FORMAT_VERSION,
                type_tag: TypePathHash::of(BLOB_TYPE),
                asset_id: *id,
                importer_version: pack_importer_version(1, 0, 0),
                dependencies: Vec::new(),
                payload_len: payload.len() as u64,
            };
            let bytes = encode_cooked_file(&header, payload).expect("encode");
            std::fs::write(self.cache.join(cooked_file_name(*id)), bytes).expect("cooked");
        }
        let manifest = AssetManifest {
            entries: entries
                .iter()
                .map(|(path, id)| ManifestEntry {
                    path: (*path).to_owned(),
                    id: *id,
                    type_path: BLOB_TYPE.to_owned(),
                })
                .collect(),
        };
        manifest.write_to_cache(&self.cache).expect("manifest");
    }

    fn server(&self) -> AssetServer {
        let mut server = AssetServer::open(AssetServerSettings {
            project_root: self.root.clone(),
            platform: "linux".into(),
            content_dir: None,
        })
        .expect("open");
        server.register_loader(BlobLoader);
        server
    }
}

fn redirects_text(root: &Path) -> String {
    std::fs::read_to_string(root.join("assets").join(REDIRECTS_FILE)).unwrap_or_default()
}

#[test]
fn move_asset_records_redirect() {
    let p = Project::new("record");
    let id = p.source("textures/a.png");
    let outcome = move_asset(&p.root, "textures/a.png", "textures/b.png").expect("move");
    assert_eq!(outcome.redirect_added, vec!["assets/textures/a.png".to_owned()]);

    let table = Redirects::load(&p.root).expect("load");
    let redirect = table.get("assets/textures/a.png").expect("recorded");
    assert_eq!(redirect.id, id);
    assert_eq!(redirect.to, "assets/textures/b.png");
    let text = redirects_text(&p.root);
    assert!(text.contains("assets/textures/a.png"), "{text}");

    // A folder move records one redirect per file under it; the redirect table file itself is
    // never treated as a moved file or a referencer.
    let rock = p.source("props/rock.png");
    let tree = p.source("props/trees/oak.png");
    let outcome = move_asset(&p.root, "props", "scenery").expect("folder move");
    assert_eq!(
        outcome.redirect_added,
        vec![
            "assets/props/rock.png".to_owned(),
            "assets/props/trees/oak.png".to_owned()
        ]
    );
    assert!(
        outcome.fixed_referencers.is_empty(),
        "{:?}",
        outcome.fixed_referencers
    );
    let table = Redirects::load(&p.root).expect("load");
    assert_eq!(table.get("assets/props/rock.png").map(|r| r.id), Some(rock));
    assert_eq!(
        table.get("assets/props/trees/oak.png").map(|r| r.to.as_str()),
        Some("assets/scenery/trees/oak.png")
    );
    assert_eq!(table.get("assets/props/trees/oak.png").map(|r| r.id), Some(tree));

    // Undo (the reverse move) restores the old path and leaves no redirect for it.
    let outcome = move_asset(&p.root, "textures/b.png", "textures/a.png").expect("undo");
    assert!(outcome.redirect_added.is_empty());
    let table = Redirects::load(&p.root).expect("load");
    assert!(table.get("assets/textures/a.png").is_none());
    assert!(table.get("assets/textures/b.png").is_none());
    assert_eq!(table.len(), 2, "the folder redirects stay");
}

#[test]
fn load_path_follows_redirect_after_move() {
    let p = Project::new("load");
    let id = p.source("a.png");
    move_asset(&p.root, "a.png", "b.png").expect("move");
    // The recook lists the asset under its new path only.
    p.cook(&[("assets/b.png", id)]);
    let mut server = p.server();

    assert_eq!(server.id_for_path("assets/b.png"), Some(id));
    assert_eq!(
        server.id_for_path("assets/a.png"),
        Some(id),
        "old path follows the redirect"
    );
    let handle = server.load_path::<Blob>("assets/a.png").expect("redirected load");
    assert_eq!(handle.id(), id);
    server.wait_for_loads();
    assert_eq!(server.get(&handle).map(|b| b.0.as_str()), Some("assets/b.png"));

    // A path with no manifest entry and no redirect is still not found.
    assert!(matches!(
        server.load_path::<Blob>("assets/never.png"),
        Err(AssetLoadError::NotFound(_))
    ));
    assert_eq!(server.redirects().len(), 1);
}

#[test]
fn redirect_never_shadows_real_asset() {
    let p = Project::new("shadow");
    let moved = p.source("a.png");
    move_asset(&p.root, "a.png", "b.png").expect("move");
    // A new, unrelated asset is created at the old path; the table still lists the redirect
    // (it was written before), but the real asset wins.
    let fresh = AssetId::new_random();
    let mut table = Redirects::load(&p.root).expect("load");
    table.insert("assets/a.png", moved, "assets/b.png");
    table.save(&p.root).expect("save");
    p.cook(&[("assets/a.png", fresh), ("assets/b.png", moved)]);
    let server = p.server();
    assert_eq!(server.id_for_path("assets/a.png"), Some(fresh));
    assert_eq!(server.id_for_path("assets/b.png"), Some(moved));
}
