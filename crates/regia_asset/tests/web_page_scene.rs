// SPDX-License-Identifier: MPL-2.0
//! The scene index of a web page pack (`web-scene` v1, ADR-17446): it round-trips, refuses damage
//! and newer files, and drives the web loader to the decoded bytes of an unchanged `.fpak`.

use regia_asset::pak::{FPAK_VERSION, PakEntry, PakReader, PakToc, encode_pak_header, pak_entry_hash};
use regia_asset::web::testing::{MemoryServerMode, MemoryWebIo};
use regia_asset::web::{
    WEB_SCENE_FORMAT_VERSION, WebAssetLoader, WebAssetRole, WebAssetState, WebLoaderPhase, WebPageScene,
    WebRangeMode, WebSceneSource, decode_verified_pak_entry, web_asset_role, web_scene_version,
};
use regia_asset::{AssetId, ManifestEntry};

const SCENE: &str = "assets/levels/beach.level.ron";
const SAND: &str = "assets/textures/sand.ktx2";
const FAR: &str = "assets/meshes/far.glb#Mesh0";

fn noise(len: usize, mut seed: u32) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        })
        .collect()
}

/// An uncompressed v2 `.fpak` with hashed, 4096-aligned entries.
fn pak(entries: &[(&str, &str, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0u8; 60];
    let mut toc = PakToc {
        entries: Vec::new(),
        manifest: Vec::new(),
        dependencies: Vec::new(),
    };
    for (path, type_path, bytes) in entries {
        out.resize(out.len().next_multiple_of(4096), 0);
        let id = AssetId::sub_asset(AssetId::NIL, path);
        toc.entries.push(PakEntry {
            id,
            type_tag: regia_core::id::TypePathHash::of(type_path),
            offset: out.len() as u64,
            size: bytes.len() as u64,
            compressed_size: bytes.len() as u64,
            block_table_offset: 0,
            hash: pak_entry_hash(bytes),
        });
        toc.manifest.push(ManifestEntry {
            path: (*path).to_owned(),
            id,
            type_path: (*type_path).to_owned(),
        });
        out.extend_from_slice(bytes);
    }
    let at = out.len() as u64;
    let toc = postcard::to_allocvec(&toc).expect("encode the table of contents");
    out.extend_from_slice(&toc);
    let header = encode_pak_header(FPAK_VERSION, 0, at, toc.len() as u64, &[0; 32]);
    out[..60].copy_from_slice(&header);
    out
}

fn beach() -> Vec<u8> {
    pak(&[
        (SCENE, "regia_scene::Level", b"(entities: [])".to_vec()),
        (SAND, "regia_asset::CookedTexture", noise(20_000, 1)),
        (FAR, "regia_render::Mesh", noise(900_000, 2)),
    ])
}

fn build(bytes: &[u8], rocks: &[u8]) -> WebPageScene {
    WebPageScene::build(
        "beach",
        SCENE,
        &[
            WebSceneSource::Pak {
                file: "beach.fpak",
                bytes,
            },
            WebSceneSource::Geometry {
                file: "rocks.vgpack",
                path: "cooked/rocks.vgpack",
                bytes: rocks,
            },
        ],
        &["assets/textures/".to_owned()],
    )
    .expect("the scene indexes")
}

#[test]
fn the_index_round_trips_and_is_reproducible() {
    let (bytes, rocks) = (beach(), noise(300_000, 3));
    let index = build(&bytes, &rocks);
    let text = index.to_json().expect("encode");
    let back = WebPageScene::parse(&text).expect("the written index parses");
    assert_eq!(back, index);
    assert_eq!(back.to_json().expect("encode"), text);
    assert_eq!(build(&bytes, &rocks).to_json().expect("encode"), text);
    assert_eq!(
        web_scene_version(text.as_bytes()),
        Ok(Some(WEB_SCENE_FORMAT_VERSION))
    );
    assert_eq!(index.range_mode, WebRangeMode::ChunkFiles);
    assert_eq!(index.startup, [SCENE, SAND]);
    let role = |path: &str| index.asset(path).expect("listed").role;
    assert_eq!(role(SCENE), WebAssetRole::Gameplay);
    assert_eq!(role(FAR), WebAssetRole::Visual, "a sub-asset has its file's role");
    assert_eq!(role("cooked/rocks.vgpack"), WebAssetRole::Visual);
    // The scene and the texture sit in the first chunk; the far mesh and the rocks stream later.
    assert_eq!(
        index.startup_chunk_files().into_iter().collect::<Vec<_>>(),
        ["beach.fpak.c00000"]
    );
}

#[test]
fn a_page_loads_the_scene_from_its_chunk_files() {
    let (bytes, rocks) = (beach(), noise(300_000, 3));
    let index = WebPageScene::parse(&build(&bytes, &rocks).to_json().expect("encode")).expect("parse");
    let mut io = served(&index, [&bytes, &rocks]);
    let plan = index
        .to_plan("beach", "https://play.example", "b1", 1, "/demo/packs")
        .expect("a plan for this page");
    let mut loader = WebAssetLoader::new(plan, &mut io).expect("the plan is valid");
    for _ in 0..200 {
        loader.step(&mut io);
    }
    assert_eq!(*loader.phase(), WebLoaderPhase::Playable);
    let scene = loader
        .take_verified(SCENE)
        .expect("the startup closure is verified");
    let entry = &index.asset(SCENE).expect("listed").entry;
    let decoded = decode_verified_pak_entry(&scene, entry, 1 << 20).expect("decode");
    assert_eq!(decoded, b"(entities: [])");
}

/// The served chunk files of both cooked files.
fn served(index: &WebPageScene, files: [&[u8]; 2]) -> MemoryWebIo {
    let mut io = MemoryWebIo::new(MemoryServerMode::IgnoresRange);
    for (pack, bytes) in index.packs.iter().zip(files) {
        for (name, chunk) in pack.split_chunk_files(bytes).expect("the indexed bytes") {
            io.serve(format!("/demo/packs/{name}"), chunk.to_vec());
        }
    }
    io
}

#[test]
fn a_page_joins_a_whole_cooked_file_and_opens_it_as_a_pak() {
    let (bytes, rocks) = (beach(), noise(300_000, 3));
    let index = build(&bytes, &rocks);
    let mut io = served(&index, [&bytes, &rocks]);
    // The first answer for a middle chunk is damaged: it is fetched again before the join.
    let retried = format!("/demo/packs/{}", index.packs[0].chunk_file_name(2));
    io.corrupt_fetches.insert(retried, 1);
    let plan = index
        .to_plan("beach", "https://play.example", "b1", 1, "/demo/packs")
        .expect("a plan for this page");
    let mut loader = WebAssetLoader::new(plan, &mut io).expect("the plan is valid");
    assert_eq!(loader.pack_state("none.fpak"), WebAssetState::Unknown);
    assert!(loader.request_pack("none.fpak", 1).is_err());
    let handle = loader.request_pack("beach.fpak", 1).expect("listed");
    assert_eq!(
        loader
            .take_verified_pack("beach.fpak")
            .expect_err("not loaded")
            .code(),
        "web_plan_invalid"
    );
    for _ in 0..200 {
        loader.step(&mut io);
    }
    assert_eq!(loader.pack_state("beach.fpak"), WebAssetState::Ready);
    assert_eq!(loader.counters().hash_mismatches, 1);
    let joined = loader.take_verified_pack("beach.fpak").expect("verified");
    assert_eq!(joined.id(), "beach.fpak");
    assert!(joined.bytes() == bytes, "the joined file is the cooked file");
    let pak = PakReader::from_bytes(joined.into_bytes(), "beach.fpak", 0).expect("a pak");
    let id = AssetId::sub_asset(AssetId::NIL, SCENE);
    assert_eq!(pak.read_decompressed(id).expect("the scene"), b"(entities: [])");
    // Releasing the file keeps only the chunk the startup set still holds.
    loader.cancel(handle, &mut io);
    assert_eq!(
        loader.counters().resident_bytes,
        index.packs[0].chunk_len(0),
        "the far chunks are released"
    );
}

#[test]
fn a_file_with_a_missing_chunk_never_joins() {
    let (bytes, rocks) = (beach(), noise(300_000, 3));
    let index = build(&bytes, &rocks);
    let mut io = served(&index, [&bytes, &rocks]);
    let missing = format!("/demo/packs/{}", index.packs[1].chunk_file_name(1));
    io.files.remove(&missing);
    let plan = index
        .to_plan("beach", "https://play.example", "b1", 1, "/demo/packs")
        .expect("a plan for this page");
    let mut loader = WebAssetLoader::new(plan, &mut io).expect("the plan is valid");
    loader.request_pack("rocks.vgpack", 1).expect("listed");
    for _ in 0..200 {
        loader.step(&mut io);
    }
    assert_eq!(*loader.phase(), WebLoaderPhase::Playable, "the scene still opens");
    assert_eq!(
        loader
            .take_verified_pack("rocks.vgpack")
            .expect_err("a chunk is missing")
            .code(),
        "web_fetch_status"
    );
}

#[test]
fn a_published_index_must_be_the_one_its_manifest_records() {
    let index = build(&beach(), &noise(5000, 3));
    let text = index.to_json().expect("encode");
    let manifest = |schema: &str, path: &str, body: &str| {
        serde_json::json!({
            "schema": schema,
            "build_id": "0123456789abcdef",
            "files": [{ "path": path, "blake3": blake3::hash(body.as_bytes()).to_hex().to_string() }],
        })
        .to_string()
    };
    let read = |manifest: &str| WebPageScene::parse_published(manifest.as_bytes(), text.as_bytes());
    let good = manifest("regia.web_package/1", "regia-web-scene.json", &text);
    let (build_id, back) = read(&good).expect("they belong together");
    assert_eq!((build_id.as_str(), back), ("0123456789abcdef", index));
    for bad in [
        manifest("regia.web_package/1", "regia-web-scene.json", "an older index"),
        manifest("regia.web_package/1", "index.html", &text),
        manifest("regia.web_package/2", "regia-web-scene.json", &text),
        "{}".to_owned(),
        "not json".to_owned(),
    ] {
        assert_eq!(
            read(&bad).expect_err("refused").code(),
            "web_plan_invalid",
            "{bad}"
        );
    }
}

#[test]
fn damage_and_newer_files_are_refused() {
    let index = build(&beach(), &noise(5000, 3));
    let text = index.to_json().expect("encode");
    let code = |text: &str| WebPageScene::parse(text).expect_err("refused").code();
    assert_eq!(
        code(&text.replace("\"format_version\": 1", "\"format_version\": 2")),
        "web_scene_newer"
    );
    let next = text.replace("regia.web_scene/1", "regia.web_scene/2");
    assert_eq!(code(&next), "web_plan_invalid", "marker and version disagree");
    let next = next.replace("\"format_version\": 1", "\"format_version\": 2");
    assert_eq!(code(&next), "web_scene_newer");
    assert_eq!(
        code(&text.replace("\"format_version\": 1", "\"format_version\": 0")),
        "web_plan_invalid"
    );
    assert_eq!(
        code(&text.replacen("\"name\"", "\"title\": \"x\",\n  \"name\"", 1)),
        "web_plan_invalid"
    );
    assert_eq!(code("{}"), "web_plan_invalid");
    assert_eq!(code("not json"), "web_plan_invalid");
    let refused = |change: &dyn Fn(&mut WebPageScene)| {
        let mut bad = index.clone();
        change(&mut bad);
        assert!(bad.validate().is_err());
    };
    refused(&|s| s.startup.retain(|p| p != SCENE));
    refused(&|s| s.name = "../beach".to_owned());
    refused(&|s| s.assets[0].entry.compressed_size = u64::MAX);
    refused(&|s| s.assets.swap(0, 1));
    refused(&|s| s.packs.swap(0, 1));
    refused(&|s| s.startup.push("zz/missing".to_owned()));
}

#[test]
fn the_builder_refuses_what_a_page_could_not_load() {
    let bytes = beach();
    let one = WebSceneSource::Pak {
        file: "beach.fpak",
        bytes: &bytes,
    };
    let two = WebSceneSource::Pak {
        file: "copy.fpak",
        bytes: &bytes,
    };
    let message = |scene: &str, sources: &[WebSceneSource<'_>], startup: &[String]| {
        WebPageScene::build("beach", scene, sources, startup)
            .expect_err("refused")
            .to_string()
    };
    assert!(message("assets/none.level.ron", &[one], &[]).contains("none of the cooked files"));
    assert!(message(SCENE, &[one, two], &[]).contains("in both"));
    assert!(message(SCENE, &[one], &["assets/sounds/".to_owned()]).contains("matches no asset"));
    let junk = WebSceneSource::Pak {
        file: "junk.fpak",
        bytes: b"not a pak",
    };
    assert!(message(SCENE, &[junk], &[]).contains("pak parse failed"));
}

#[test]
fn roles_follow_the_path_and_the_cooked_type() {
    for (path, ty, role) in [
        ("a/wave.ogg", "x", WebAssetRole::Audio),
        ("a/hud.ui.ron", "x", WebAssetRole::Ui),
        ("a/sand.mat.ron", "x", WebAssetRole::Visual),
        (
            "a/rock.glb#Hull",
            "regia_physics::CollisionShape",
            WebAssetRole::Collision,
        ),
        ("a/spawn.ron", "x", WebAssetRole::Gameplay),
    ] {
        assert_eq!(web_asset_role(path, ty), role, "{path}");
    }
}
