// SPDX-License-Identifier: MPL-2.0
//! A glTF `alphaMode: MASK` material turns coverage-preserving mips on for its base color image
//! (ADR-17182): the material's cutoff is used when the image's `.meta` sets none, the lowest one when
//! several MASK materials share the image, and every other image cooks byte for byte as before. All
//! fixtures are synthetic.
//!
//! Run with `--nocapture` to see the coverage tables.

use std::path::{Path, PathBuf};

use base64::Engine as _;
use image::ImageEncoder;
use regia_asset::{
    AssetId, AssetManifest, CookedStandardMaterial, CookedTexture, MetaSidecar, TextureCookUsage,
    TextureSlot, cooked_cache_dir, cooked_file_name, decode_cooked_file, meta_path_for,
};
use regia_asset_pipeline::alpha_coverage::coverage;
use regia_asset_pipeline::cook_cache::{SharedCacheChoice, SharedCacheConfig, SharedCacheMode};
use regia_asset_pipeline::{
    CookOptions, CookReport, TextureCookQuality, cook_project, cook_project_with_shared_cache,
    cook_texture_rgba8, cook_texture_rgba8_coverage,
};
use regia_test_utils::{TempDir, unique_temp_dir, write_atomic};
use serde_json::{Value, json};

const SIZE: u32 = 256;

/// A 256×256 card of about 300 small soft-edged leaves on a transparent background.
fn leaves() -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let discs: Vec<(f32, f32, f32)> = (0..300)
        .map(|_| {
            let (x, y) = ((next() % SIZE) as f32, (next() % SIZE) as f32);
            (x, y, 1.5 + (next() % 1000) as f32 / 400.0)
        })
        .collect();
    (0..SIZE * SIZE)
        .flat_map(|i| {
            let (x, y) = ((i % SIZE) as f32 + 0.5, (i / SIZE) as f32 + 0.5);
            let alpha = discs
                .iter()
                .map(|(cx, cy, r)| (r + 0.5 - (x - cx).hypot(y - cy)).clamp(0.0, 1.0))
                .fold(0.0, f32::max);
            [40, 90 + (i % 7) as u8 * 10, 30, (alpha * 255.0).round() as u8]
        })
        .collect()
}

fn leaves_png() -> Vec<u8> {
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&leaves(), SIZE, SIZE, image::ExtendedColorType::Rgba8)
        .expect("encode PNG");
    png
}

/// The leaves cooked without a cutoff: what every cook of the image wrote before ADR-17182.
fn plain() -> Vec<u8> {
    cook_texture_rgba8(
        SIZE,
        SIZE,
        &leaves(),
        TextureCookUsage::ColorSrgb,
        "linux",
        TextureCookQuality::High,
    )
    .expect("plain cook")
    .ktx2
    .to_vec()
}

fn covered(cutoff: f32) -> Vec<u8> {
    cook_texture_rgba8_coverage(
        SIZE,
        SIZE,
        &leaves(),
        TextureCookUsage::ColorSrgb,
        "linux",
        TextureCookQuality::High,
        Some(cutoff),
    )
    .expect("coverage cook")
    .ktx2
    .to_vec()
}

/// A material reading texture 0 as its base color.
fn material(name: &str, alpha: &Value) -> Value {
    let mut out = json!({"name": name, "pbrMetallicRoughness": {"baseColorTexture": {"index": 0}}});
    for (key, value) in alpha.as_object().expect("alpha fields") {
        out[key] = value.clone();
    }
    out
}

fn mask(name: &str, cutoff: f32) -> Value {
    material(name, &json!({"alphaMode": "MASK", "alphaCutoff": cutoff}))
}

/// One triangle per material and its buffer. `embedded` appends the image to the buffer; otherwise
/// the document names `../leaves.png`.
fn document(materials: &[Value], embedded: bool) -> (Value, Vec<u8>) {
    let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    let mut bin: Vec<u8> = positions.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut views = vec![json!({"buffer": 0, "byteLength": bin.len()})];
    let image = if embedded {
        let png = leaves_png();
        views.push(json!({"buffer": 0, "byteOffset": bin.len(), "byteLength": png.len()}));
        bin.extend_from_slice(&png);
        json!({"name": "leaves", "bufferView": 1, "mimeType": "image/png"})
    } else {
        json!({"uri": "../leaves.png", "mimeType": "image/png"})
    };
    bin.resize(bin.len().next_multiple_of(4), 0);
    let primitives: Vec<Value> = (0..materials.len())
        .map(|i| json!({"attributes": {"POSITION": 0}, "material": i}))
        .collect();
    let doc = json!({
        "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}], "meshes": [{"primitives": primitives}],
        "materials": materials, "textures": [{"source": 0}], "images": [image],
        "buffers": [{"byteLength": bin.len()}], "bufferViews": views,
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                       "min": [0, 0, 0], "max": [1, 1, 0]}]
    });
    (doc, bin)
}

struct Project(PathBuf);

impl Project {
    /// A project with `assets/leaves.png` and no model.
    fn new() -> Self {
        let root = unique_temp_dir("gltf-mask-coverage");
        std::fs::create_dir_all(root.join("assets/models")).expect("assets");
        write_atomic(
            &root.join("Regia.toml"),
            b"[project]\nname = \"gltf-mask-coverage\"\nid = \"dev.regia.gltf_mask_coverage\"\nversion = \"0.1.0\"\n",
        )
        .expect("Regia.toml");
        write_atomic(&root.join("assets/leaves.png"), &leaves_png()).expect("image");
        Self(root)
    }

    /// One triangle per material, as a `.glb`. `embedded` stores the image in it; otherwise the
    /// model names `../leaves.png`.
    fn model(&self, name: &str, materials: &[Value], embedded: bool) {
        let (doc, bin) = document(materials, embedded);
        let mut doc = serde_json::to_vec(&doc).expect("JSON");
        doc.resize(doc.len().next_multiple_of(4), b' ');
        let mut glb = b"glTF".to_vec();
        let total = 12 + 8 + doc.len() + 8 + bin.len();
        for word in [2, total as u32, doc.len() as u32] {
            glb.extend_from_slice(&word.to_le_bytes());
        }
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&doc);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
        write_atomic(&self.0.join(format!("assets/models/{name}.glb")), &glb).expect("model");
    }

    /// [`Self::model`] as a `.gltf` naming `../leaves.png`. A `.glb` with an external image is
    /// imported on every cook; only this form is skipped and restored from a shared cache.
    fn gltf_model(&self, name: &str, materials: &[Value]) {
        let (mut doc, bin) = document(materials, false);
        let data = base64::engine::general_purpose::STANDARD.encode(bin);
        doc["buffers"][0]["uri"] = json!(format!("data:application/octet-stream;base64,{data}"));
        let bytes = serde_json::to_vec(&doc).expect("JSON");
        write_atomic(&self.0.join(format!("assets/models/{name}.gltf")), &bytes).expect("model");
    }

    fn image_settings(&self, settings: &str) {
        let path = meta_path_for(&self.0.join("assets/leaves.png"));
        let mut meta = if path.exists() {
            self.image_meta()
        } else {
            MetaSidecar::new("texture", AssetId::new_random())
        };
        meta.settings = Some(settings.into());
        write_atomic(&path, meta.to_ron_string().expect("ron").as_bytes()).expect("image meta");
    }

    fn image_meta(&self) -> MetaSidecar {
        let path = meta_path_for(&self.0.join("assets/leaves.png"));
        MetaSidecar::from_ron(&std::fs::read(path).expect("image meta")).expect("parse image meta")
    }

    fn options(&self) -> CookOptions {
        CookOptions {
            project_root: self.0.clone(),
            platform: "linux".into(),
            incremental: true,
        }
    }

    fn cook(&self) -> CookReport {
        let report = cook_project(self.options()).expect("cook");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        report
    }

    fn cache(&self) -> PathBuf {
        cooked_cache_dir(&self.0, "linux")
    }

    /// Every manifest row's path and id, sorted.
    fn rows(&self) -> Vec<(String, AssetId)> {
        let manifest = AssetManifest::read_from_cache(&self.cache())
            .expect("manifest")
            .expect("present");
        let mut rows: Vec<_> = manifest.entries.into_iter().map(|e| (e.path, e.id)).collect();
        rows.sort();
        rows
    }

    fn payload(&self, id: AssetId) -> Vec<u8> {
        let bytes = std::fs::read(self.cache().join(cooked_file_name(id))).expect("cooked file");
        decode_cooked_file(&bytes).expect("header").1.to_vec()
    }

    /// The base color texture id of each of a model's materials, in manifest order.
    fn base_colors(&self, name: &str) -> Vec<AssetId> {
        let manifest = AssetManifest::read_from_cache(&self.cache())
            .expect("manifest")
            .expect("present");
        let ids: Vec<_> = manifest
            .entries
            .iter()
            .filter(|e| {
                e.path
                    .split_once('#')
                    .is_some_and(|(file, _)| Path::new(file).file_stem() == Some(name.as_ref()))
                    && e.type_path == "regia_asset::CookedStandardMaterial"
            })
            .map(|e| {
                let material = CookedStandardMaterial::from_postcard(&self.payload(e.id)).expect("material");
                match material.authored.base.base_color_map {
                    Some(TextureSlot::Asset(id)) => id,
                    other => panic!("{}: no texture asset: {other:?}", e.path),
                }
            })
            .collect();
        assert!(!ids.is_empty(), "{name} has materials");
        ids
    }

    fn ktx2(&self, id: AssetId) -> Vec<u8> {
        CookedTexture::from_postcard(&self.payload(id))
            .expect("texture")
            .ktx2
            .to_vec()
    }

    /// The one texture all of a model's materials share.
    fn texture(&self, name: &str) -> Vec<u8> {
        let ids = self.base_colors(name);
        assert!(ids.iter().all(|id| *id == ids[0]), "one texture: {ids:?}");
        self.ktx2(ids[0])
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The fraction of texels at or above `cutoff` at every level of a cooked KTX2.
fn level_coverage(ktx2: &[u8], cutoff: f32) -> Vec<(u32, f32)> {
    let texture = regia_render::CompressedTexture::from_ktx2(ktx2).expect("ktx2");
    (0..)
        .map_while(|level| texture.decode_level_rgba8(level))
        .map(|t| (t.width * t.height, coverage(&t.rgba, 3, cutoff)))
        .collect()
}

fn conflicts(report: &CookReport) -> Vec<&String> {
    report
        .warnings
        .iter()
        .filter(|w| w.contains("mask_cutoff_conflict"))
        .collect()
}

fn same(got: &[u8], want: &[u8], what: &str) {
    // Not `assert_eq!`: a failure would print both files.
    assert!(got == want, "{what}: the cooked KTX2 differs");
}

#[test]
fn a_mask_material_without_a_meta_cutoff_keeps_every_mips_coverage() {
    // glTF's default cutoff is 0.5 when the material names none.
    let unnamed = material("card", &json!({"alphaMode": "MASK"}));
    for (what, embedded, card, cutoff) in [
        ("external, default cutoff", false, unnamed.clone(), 0.5),
        ("embedded, default cutoff", true, unnamed, 0.5),
        ("external, 0.3", false, mask("card", 0.3), 0.3),
    ] {
        let project = Project::new();
        project.model("tree", &[card], embedded);
        let report = project.cook();
        assert!(conflicts(&report).is_empty(), "{:?}", report.warnings);
        let ktx2 = project.texture("tree");
        let levels = level_coverage(&ktx2, cutoff);
        eprintln!("{what}: {levels:?}");
        let c0 = levels[0].1;
        assert!((0.05..0.6).contains(&c0), "a sparse mask: {c0}");
        assert_eq!(levels.len(), 9, "the whole chain");
        for (level, (texels, c)) in levels.iter().enumerate() {
            // 4 % where a level has 64 texels or more (the cook's 2 % and the encoder's 2 %); half
            // a texel's share below, the closest such a level can be.
            let allowed = if *texels >= 64 {
                0.04
            } else {
                0.5 / *texels as f32 + 1e-6
            };
            assert!(
                (c - c0).abs() <= allowed,
                "{what} level {level}: {c} vs mip 0 {c0}"
            );
        }
        same(&ktx2, &covered(cutoff), what);
    }
}

#[test]
fn an_explicit_meta_cutoff_wins_over_the_materials() {
    let project = Project::new();
    project.image_settings("(alpha_cutoff: Some(0.25))");
    project.model("tree", &[mask("card", 0.7)], false);
    project.cook();
    same(&project.texture("tree"), &covered(0.25), "the .meta's 0.25");
    // The image's own settings still own the image's own id.
    assert_eq!(project.base_colors("tree"), [project.image_meta().id]);
}

#[test]
fn mask_materials_sharing_an_image_use_the_lowest_cutoff_and_warn() {
    for embedded in [false, true] {
        let project = Project::new();
        project.model("tree", &[mask("near leaf", 0.6), mask("far leaf", 0.3)], embedded);
        let report = project.cook();
        same(&project.texture("tree"), &covered(0.3), "the lowest cutoff");
        let warnings = conflicts(&report);
        assert_eq!(warnings.len(), 1, "{:?}", report.warnings);
        for part in ["tree.glb", "leaves", "near leaf", "0.6", "far leaf", "0.3"] {
            assert!(warnings[0].contains(part), "{part}: {}", warnings[0]);
        }
    }

    // Equal cutoffs are no conflict.
    let project = Project::new();
    project.model("tree", &[mask("a", 0.4), mask("b", 0.4)], false);
    let report = project.cook();
    assert!(conflicts(&report).is_empty(), "{:?}", report.warnings);
    same(&project.texture("tree"), &covered(0.4), "the common cutoff");

    // The image's `.meta` settles it, so nothing is left to warn about.
    let project = Project::new();
    project.image_settings("(alpha_cutoff: Some(0.5))");
    project.model("tree", &[mask("near leaf", 0.6), mask("far leaf", 0.3)], false);
    let report = project.cook();
    assert!(conflicts(&report).is_empty(), "{:?}", report.warnings);
    same(&project.texture("tree"), &covered(0.5), "the .meta's 0.5");
}

#[test]
fn opaque_and_blend_materials_cook_byte_for_byte_as_before() {
    let plain = plain();
    for (what, alpha) in [
        ("no alphaMode", json!({})),
        ("OPAQUE", json!({"alphaMode": "OPAQUE"})),
        ("BLEND", json!({"alphaMode": "BLEND"})),
    ] {
        for embedded in [false, true] {
            let project = Project::new();
            project.model("tree", &[material("card", &alpha)], embedded);
            project.cook();
            same(&project.texture("tree"), &plain, what);
            if !embedded {
                assert_eq!(project.base_colors("tree"), [project.image_meta().id], "{what}");
            }
        }
    }
}

#[test]
fn a_meta_cutoff_of_zero_keeps_the_plain_chain() {
    let project = Project::new();
    project.image_settings("(alpha_cutoff: Some(0.0))");
    project.model("tree", &[mask("near leaf", 0.6), mask("far leaf", 0.3)], false);
    let report = project.cook();
    assert!(conflicts(&report).is_empty(), "{:?}", report.warnings);
    same(&project.texture("tree"), &plain(), "alpha_cutoff 0");
    assert_eq!(
        project.base_colors("tree"),
        [project.image_meta().id; 2],
        "both materials"
    );
}

/// Cutoffs no texel can pass, or every texel passes, have no coverage to keep.
#[test]
fn a_cutoff_that_tests_nothing_leaves_the_chain_alone() {
    for cutoff in [0.0, 1.5] {
        let project = Project::new();
        project.model("tree", &[mask("card", cutoff)], false);
        project.cook();
        same(
            &project.texture("tree"),
            &plain(),
            &format!("alphaCutoff {cutoff}"),
        );
    }
}

/// The share key carries the derived cutoff: a masked and an opaque model of one image each get
/// their own cook, in either order, on a skip, and from a shared cache.
#[test]
fn models_sharing_one_image_file_keep_separate_cooks_and_stable_ids() {
    let opaque = material("card", &json!({}));
    for (first, second) in [("a", "b"), ("b", "a")] {
        let origin = Project::new();
        origin.gltf_model(first, std::slice::from_ref(&opaque));
        origin.gltf_model(second, &[mask("card", 0.5)]);
        let store = TempDir::new("gltf-mask-coverage-store");
        let shared = |mode| {
            let mut config = SharedCacheConfig::new(store.path(), mode);
            config.engine_build_id = Some("gltf-mask-coverage-test".into());
            SharedCacheChoice::Use(config)
        };
        let published = cook_project_with_shared_cache(origin.options(), &shared(SharedCacheMode::ReadWrite))
            .expect("cook");
        assert!(published.errors.is_empty(), "{:?}", published.errors);
        same(&origin.texture(first), &plain(), "the opaque model");
        same(&origin.texture(second), &covered(0.5), "the masked model");
        assert_eq!(origin.base_colors(first), [origin.image_meta().id]);
        assert_ne!(origin.base_colors(first), origin.base_colors(second));

        let rows = origin.rows();
        assert!(
            rows.iter().all(|(path, _)| !path.contains(".gltf#texture/")),
            "shared textures are listed under the image: {rows:?}"
        );
        let again = origin.cook();
        assert_eq!(again.cooked, 0, "nothing changed");
        assert_eq!(origin.rows(), rows, "a skipped cook keeps its rows");

        let checkout = Project::new();
        for name in [first, second] {
            let rel = format!("assets/models/{name}.gltf");
            for path in [PathBuf::from(&rel), meta_path_for(Path::new(&rel))] {
                std::fs::copy(origin.0.join(&path), checkout.0.join(&path)).expect("checkout");
            }
        }
        let image_meta = meta_path_for(Path::new("assets/leaves.png"));
        std::fs::copy(origin.0.join(&image_meta), checkout.0.join(&image_meta)).expect("checkout");
        let restored = cook_project_with_shared_cache(checkout.options(), &shared(SharedCacheMode::Read))
            .expect("restore");
        assert!(restored.errors.is_empty(), "{:?}", restored.errors);
        assert_eq!(restored.shared_cache.expect("summary").hits, 2);
        assert_eq!(checkout.rows(), rows, "a restored cook lists the same rows");
    }
}
