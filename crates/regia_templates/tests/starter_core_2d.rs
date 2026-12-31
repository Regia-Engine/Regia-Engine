// SPDX-License-Identifier: MPL-2.0
//! The `core_2d` starter pack and the v0.9.4 starter-content rules (`docs/specs/143` § 7): the
//! checked-in pack verifies, holds every listed piece, regenerates bit-identically and fits its
//! budget; v0.9.4 packs and template asset folders accept CC0-1.0 only; the `Assisted` origin
//! round-trips and renders like `Authored`; every 3D and blank template ships a 512x288 thumbnail.

use regia_templates::starter::{
    self, CORE_2D_PACK_ID, LICENSES_FILE, LicenseManifest, Origin, PROVENANCE_SUFFIX, Provenance,
    StarterPack, VerifyReport,
};
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn templates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("templates")
}

fn core_2d() -> StarterPack {
    starter::open_pack(&repo_root(), CORE_2D_PACK_ID).expect("the core_2d pack opens")
}

fn codes(report: &VerifyReport) -> Vec<(String, String)> {
    report
        .problems
        .iter()
        .map(|p| (p.asset.clone(), p.code.clone()))
        .collect()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy folder");
    for entry in std::fs::read_dir(from).expect("read the folder") {
        let entry = entry.expect("read a folder entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a file");
        }
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read a folder")
        .map(|e| e.expect("read an entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else {
            let rel = path.strip_prefix(root).expect("under the root");
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// `starter.verify` on the checked-in `core_2d` pack: clean, every asset CC0-1.0, and every
/// piece spec 143 § 7.1 lists is present under its class.
#[test]
fn starter_verify_core_2d() {
    let pack = core_2d();
    let report = starter::verify(&pack);
    assert!(report.ok, "core_2d verifies: {:#?}", report.problems);
    let all: Vec<&str> = pack
        .manifest
        .classes
        .values()
        .flatten()
        .map(String::as_str)
        .collect();
    let has = |id: &str| all.contains(&id);
    for anim in ["idle", "run", "jump", "fall", "hurt", "attack"] {
        for view in ["side", "8dir"] {
            let id = format!("sprites/player_{view}_{anim}.png");
            assert!(has(&id), "core_2d lists {id}");
        }
    }
    for id in [
        "sprites/enemy_slime.png",
        "sprites/enemy_bat.png",
        "sprites/enemy_beetle.png",
        "sprites/pickup_coin.png",
        "sprites/pickup_key.png",
        "sprites/pickup_heart.png",
        "sprites/pickup_chest.png",
        "sprites/pickup_flag.png",
        "sprites/sprites.atlas.ron",
        "tiles/terrain.png",
        "tiles/terrain.atlas.ron",
        "tiles/terrain.autotile.ron",
        "backgrounds/parallax_far.png",
        "backgrounds/parallax_mid.png",
        "backgrounds/parallax_near.png",
        "props/props_small.png",
        "props/props_tall.png",
        "props/props.atlas.ron",
        "ui/hud_icons.png",
        "ui/frame_pause.png",
        "ui/frame_win.png",
        "ui/frame_lose.png",
        "ui/ui.atlas.ron",
        "fonts/regia_pixel.ttf",
        "music/loop_bright.wav",
        "music/loop_calm.wav",
    ] {
        assert!(has(id), "core_2d lists {id}");
    }
    let autotile = std::fs::read_to_string(pack.root.join("tiles/terrain.autotile.ron"))
        .expect("the autotile file reads");
    assert!(
        autotile.contains("Blob47(") && autotile.contains("Edge16("),
        "{autotile}"
    );
    for sfx in [
        "jump",
        "land",
        "coin",
        "hit",
        "hurt",
        "death",
        "door",
        "checkpoint",
        "win",
        "lose",
        "ui_click",
    ] {
        let id = format!("sfx/{sfx}.wav");
        assert!(has(&id), "core_2d lists {id}");
    }
    let licenses = starter::read_licenses(&pack).expect("licenses.ron reads");
    assert_eq!(
        licenses.summary.keys().map(String::as_str).collect::<Vec<_>>(),
        ["CC0-1.0"]
    );
}

/// Every checked-in file of `core_2d` is what the generators write today, byte for byte.
#[test]
fn core_2d_regenerates_bit_identically() {
    let out = regia_test_utils::unique_temp_dir("starter-2d-regen").join(CORE_2D_PACK_ID);
    let summary = starter::build_core_2d_pack(&out).expect("the core_2d pack builds");
    let checked_in = core_2d().root;
    let mut files = Vec::new();
    collect_files(&out, &out, &mut files);
    let mut on_disk = Vec::new();
    collect_files(&checked_in, &checked_in, &mut on_disk);
    assert_eq!(files, on_disk, "the generated and checked-in file lists match");
    assert_eq!(files.len(), summary.files);
    for rel in &files {
        let fresh = std::fs::read(out.join(rel)).expect("read a generated file");
        let kept = std::fs::read(checked_in.join(rel)).expect("read a checked-in file");
        assert!(
            fresh == kept,
            "{rel} differs from a fresh generation; run the gen_starter_2d example"
        );
    }
}

/// `core_2d` stays within spec 143 § 7.1's budget: 8 MiB source, 4 MiB cooked.
#[test]
fn core_2d_fits_its_budget() {
    let pack = core_2d();
    assert!(pack.manifest.budget.source_mb <= 8, "{:?}", pack.manifest.budget);
    assert!(pack.manifest.budget.cooked_mb <= 4, "{:?}", pack.manifest.budget);
    let mut files = Vec::new();
    collect_files(&pack.root, &pack.root, &mut files);
    let source: u64 = files
        .iter()
        .map(|f| std::fs::metadata(pack.root.join(f)).expect("stat").len())
        .sum();
    assert!(source <= 8 * 1024 * 1024, "core_2d source is {source} bytes");
    let cooked: u64 = pack
        .manifest
        .classes
        .values()
        .flatten()
        .map(|asset| {
            let bytes = std::fs::read(pack.root.join(asset)).expect("read an asset");
            starter::estimated_cooked_bytes(asset, &bytes)
        })
        .sum();
    assert!(
        cooked <= 4 * 1024 * 1024,
        "core_2d cooked estimate is {cooked} bytes"
    );
}

/// Rewrites one asset's sidecar license and the matching `licenses.ron` entry and summary, so the
/// license check is the only thing that can fail.
fn relicense(pack: &StarterPack, asset: &str, license: &str) {
    let sidecar = pack.root.join(format!("{asset}{PROVENANCE_SUFFIX}"));
    let text = std::fs::read_to_string(&sidecar).expect("read the sidecar");
    let mut record: Provenance = starter::from_ron(asset, &text).expect("the sidecar parses");
    record.license = license.into();
    std::fs::write(&sidecar, starter::to_ron(&record).expect("write the record")).expect("write");
    let mut licenses: LicenseManifest = starter::read_licenses(pack).expect("licenses.ron reads");
    for entry in &mut licenses.entries {
        if entry.asset == asset {
            entry.license = license.into();
        }
    }
    std::fs::write(
        pack.root.join(LICENSES_FILE),
        starter::to_ron(&licenses).expect("write licenses.ron"),
    )
    .expect("write licenses.ron");
}

/// A CC-BY (off every allow list) or OFL-1.1 (allowed for older packs) asset in a v0.9.4 pack is a
/// `starter_license_rejected` from `starter.verify`, and a CC-BY asset under a template's `assets/`
/// folder fails the template license check `check-provenance` runs.
#[test]
fn provenance_rejects_non_cc0_in_v094_packs() {
    for (tag, license) in [("ccby", "CC-BY-4.0"), ("ofl", "OFL-1.1")] {
        let root = regia_test_utils::unique_temp_dir(&format!("starter-2d-{tag}"));
        copy_tree(&core_2d().root, &starter::pack_dir(&root, CORE_2D_PACK_ID));
        let pack = starter::open_pack(&root, CORE_2D_PACK_ID).expect("the copy opens");
        let asset = "fonts/regia_pixel.ttf";
        relicense(&pack, asset, license);
        let report = starter::verify(&pack);
        assert!(!report.ok, "{license} is rejected");
        assert!(
            codes(&report).contains(&(asset.to_owned(), "starter_license_rejected".to_owned())),
            "{license}: {:#?}",
            report.problems
        );
    }
    assert!(
        starter::pack_license_allowed("core", "OFL-1.1"),
        "older packs keep OFL-1.1"
    );
    assert!(!starter::pack_license_allowed(CORE_2D_PACK_ID, "OFL-1.1"));

    let clean = starter::check_template_licenses(&templates_dir()).expect("the templates check runs");
    assert!(clean.is_empty(), "the shipped templates pass: {clean:#?}");
    let copy = regia_test_utils::unique_temp_dir("starter-template-ccby").join("templates");
    copy_tree(&templates_dir(), &copy);
    let thumb = format!("blank/{}", starter::THUMBNAIL_FILE);
    let sidecar = copy.join(format!("{thumb}{PROVENANCE_SUFFIX}"));
    let text = std::fs::read_to_string(&sidecar).expect("the thumbnail has a sidecar");
    let mut record: Provenance = starter::from_ron(&thumb, &text).expect("the sidecar parses");
    record.license = "CC-BY-4.0".into();
    std::fs::write(&sidecar, starter::to_ron(&record).expect("write")).expect("write");
    let problems = starter::check_template_licenses(&copy).expect("the check runs");
    assert!(
        problems
            .iter()
            .any(|p| p.asset == thumb && p.code == "starter_license_rejected"),
        "{problems:#?}"
    );
    std::fs::remove_file(&sidecar).expect("remove the sidecar");
    let problems = starter::check_template_licenses(&copy).expect("the check runs");
    assert!(
        problems
            .iter()
            .any(|p| p.asset == thumb && p.code == "starter_license_rejected"),
        "a template asset with no sidecar is rejected: {problems:#?}"
    );
}

/// `Assisted(author, process)` parses and writes in `*.provenance.ron` v1, and `ATTRIBUTION.md`
/// and the credits page name its author the way they name an `Authored` one.
#[test]
fn assisted_origin_round_trip() {
    let text = r#"(
    format_version: 1,
    asset: "sprites/hero.png",
    origin: Assisted(author: "Regia contributors", process: "generated externally, then edited by hand"),
    license: "CC0-1.0",
    attribution_required: false,
    attribution_text: None,
    copyright_holder: None,
    created: "2026-12-12",
    content_hash: "b3:0000000000000000000000000000000000000000000000000000000000000000",
)
"#;
    let record: Provenance = starter::from_ron("sprites/hero.png", text).expect("Assisted parses");
    assert_eq!(
        record.origin,
        Origin::Assisted {
            author: "Regia contributors".into(),
            process: "generated externally, then edited by hand".into(),
        }
    );
    let written = starter::to_ron(&record).expect("Assisted writes");
    assert!(written.contains("Assisted("), "{written}");
    let reread: Provenance = starter::from_ron("sprites/hero.png", &written).expect("re-reads");
    assert_eq!(reread, record);
    assert_eq!(record.origin.source(), "Regia contributors");

    let mut licenses = starter::read_licenses(&core_2d()).expect("licenses.ron reads");
    licenses.entries = vec![record.clone()];
    let attribution = starter::render_attribution(&licenses);
    assert!(
        attribution.contains("assets made by `Regia contributors`"),
        "{attribution}"
    );

    // A pack holding the record: its credit line reads like an Authored one.
    let root = regia_test_utils::unique_temp_dir("starter-assisted");
    let dir = starter::pack_dir(&root, "assisted");
    std::fs::create_dir_all(dir.join("sprites")).expect("create the pack");
    let bytes = b"not really a png".to_vec();
    let mut record = record;
    record.content_hash = starter::content_hash(&bytes);
    std::fs::write(dir.join("sprites/hero.png"), &bytes).expect("write the asset");
    std::fs::write(
        dir.join(format!("sprites/hero.png{PROVENANCE_SUFFIX}")),
        starter::to_ron(&record).expect("write"),
    )
    .expect("write the sidecar");
    let manifest = "(\n    format_version: 1,\n    id: \"assisted\",\n    version: \"0.1.0\",\n    min_engine: \"0.9\",\n    budget: (source_mb: 1, cooked_mb: 1, per_class: {}),\n    classes: {\"sprites\": [\"sprites/hero.png\"]},\n    locales_covered: [\"en\"],\n)\n";
    std::fs::write(dir.join(starter::PACK_FILE), manifest).expect("write pack.ron");
    let pack = starter::open_pack(&root, "assisted").expect("the pack opens");
    let credits = starter::pack_credits(&pack).expect("credits");
    let line = credits
        .lines
        .iter()
        .find(|l| l.file.ends_with("sprites/hero.png"))
        .expect("the asset has a credit line");
    assert!(
        line.credit.contains("authored by Regia contributors"),
        "{}",
        line.credit
    );
    let page = starter::render_credits_page(&credits.lines);
    assert!(page.contains("authored by Regia contributors"), "{page}");
}

/// Every 3D and blank template ships `assets/thumbnail.png` at 512x288, on disk and in the files
/// `regia new` writes.
#[test]
fn template_thumbnails_are_512x288() {
    assert_eq!((starter::THUMBNAIL_WIDTH, starter::THUMBNAIL_HEIGHT), (512, 288));
    for id in ["blank", "first_person", "third_person", "top_down", "net_game"] {
        assert!(
            starter::THUMBNAIL_TEMPLATES.contains(&id),
            "{id} gets a thumbnail"
        );
        let path = templates_dir().join(id).join(starter::THUMBNAIL_FILE);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let (_, w, h) = starter::decode_png(&bytes).expect("the thumbnail decodes");
        assert_eq!((w, h), (512, 288), "{id} thumbnail size");
        let shipped = regia_templates::template_binary_files(id)
            .iter()
            .find(|(rel, _)| *rel == starter::THUMBNAIL_FILE)
            .map(|(_, b)| *b)
            .unwrap_or_else(|| panic!("{id} ships its thumbnail"));
        assert_eq!(shipped, bytes.as_slice(), "{id} ships the checked-in thumbnail");
    }
}

/// The template asset files (thumbnails, 3D audio, HUD icons) are what the generators write
/// today, byte for byte, each with its CC0 sidecar.
#[test]
fn template_assets_regenerate_bit_identically() {
    let out = regia_test_utils::unique_temp_dir("starter-template-assets").join("templates");
    let written = starter::build_template_assets(&out).expect("the template assets build");
    assert!(!written.is_empty());
    for rel in &written {
        let fresh = std::fs::read(out.join(rel)).expect("read a generated file");
        let kept =
            std::fs::read(templates_dir().join(rel)).unwrap_or_else(|e| panic!("{rel} is checked in: {e}"));
        assert!(
            fresh == kept,
            "{rel} differs from a fresh generation; run the gen_starter_2d example"
        );
    }
    for id in starter::THUMBNAIL_TEMPLATES {
        let files = regia_templates::template_binary_files(id);
        for rel in starter::TEMPLATE_UI_ASSETS {
            assert!(files.iter().any(|(r, _)| *r == rel), "{id} ships {rel}");
        }
        for rel in starter::TEMPLATE_AUDIO_3D
            .into_iter()
            .chain(starter::TEMPLATE_MESHES_3D)
        {
            let shipped = files.iter().any(|(r, _)| *r == rel);
            assert_eq!(shipped, id != "blank", "{id} ships {rel} only as a 3D template");
        }
    }
}

/// The UI font is a TrueType font that maps all of printable ASCII to drawable outlines, and
/// every 2D image decodes at a whole number of 16 px tiles.
#[test]
fn core_2d_font_and_images_are_well_formed() {
    use skrifa::MetadataProvider;
    use skrifa::instance::{LocationRef, Size};
    use skrifa::outline::DrawSettings;
    use skrifa::outline::pen::NullPen;
    let pack = core_2d();
    let bytes = std::fs::read(pack.root.join("fonts/regia_pixel.ttf")).expect("read the font");
    let font = skrifa::FontRef::new(&bytes).expect("the font parses");
    let charmap = font.charmap();
    let outlines = font.outline_glyphs();
    for c in ' '..='~' {
        let glyph = charmap.map(c).unwrap_or_else(|| panic!("{c:?} is mapped"));
        if c != ' ' {
            let outline = outlines
                .get(glyph)
                .unwrap_or_else(|| panic!("{c:?} has an outline"));
            let settings = DrawSettings::unhinted(Size::unscaled(), LocationRef::default());
            outline
                .draw(settings, &mut NullPen)
                .unwrap_or_else(|e| panic!("{c:?} draws: {e}"));
        }
    }
    for asset in pack
        .manifest
        .classes
        .values()
        .flatten()
        .filter(|a| a.ends_with(".png"))
    {
        let png = std::fs::read(pack.root.join(asset)).expect("read an image");
        let (_, w, h) = starter::decode_png(&png).unwrap_or_else(|e| panic!("{asset}: {e}"));
        if asset.starts_with("backgrounds/") {
            // Parallax layers are whole screens at the 320x180 reference resolution, not tile atlases.
            assert_eq!((w, h), (320, 180), "{asset} is {w}x{h}");
        } else {
            assert!(w % 16 == 0 && h % 16 == 0, "{asset} is {w}x{h}");
        }
    }
}

/// Every template mesh is a valid glTF 2.0 binary with the attributes the importer needs.
#[test]
fn template_meshes_are_well_formed() {
    for rel in starter::TEMPLATE_MESHES_3D {
        let path = templates_dir().join(starter::SHARED_TEMPLATE_DIR).join(rel);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let gltf = gltf::Gltf::from_slice(&bytes).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let mesh = gltf.meshes().next().unwrap_or_else(|| panic!("{rel}: no mesh"));
        for primitive in mesh.primitives() {
            for semantic in [
                gltf::Semantic::Positions,
                gltf::Semantic::Normals,
                gltf::Semantic::TexCoords(0),
            ] {
                assert!(primitive.get(&semantic).is_some(), "{rel}: no {semantic:?}");
            }
            let indices = primitive.indices().unwrap_or_else(|| panic!("{rel}: no indices"));
            assert_eq!(indices.count() % 3, 0, "{rel}: not a triangle list");
        }
    }
}
