// SPDX-License-Identifier: MPL-2.0
//! Project-scoped external image identity and encode reuse (ADR-8055).
//!
//! glTF import results keep their local sub paths for the importer cache and voxel cooks.
//! The published manifest maps those ids to the owning image's path. No cooked format changes.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_asset::{AssetId, ManifestEntry, TextureCookUsage, cooked_file_name};

use crate::db::AssetDatabase;
use crate::texture_settings::{TextureImporterSettings, usage_from_file_name};
use crate::{CookError, TextureCookQuality};

const VARIANT: &str = "gltf_texture/";
/// Image extensions (ASCII case-insensitive) whose external files get a shared identity.
const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "tga", "bmp"];
/// Length of a BLAKE3 digest in lowercase hex, the variant label after `VARIANT`.
const VARIANT_HASH_LEN: usize = 64;
const USAGES: [TextureCookUsage; 5] = [
    TextureCookUsage::ColorSrgb,
    TextureCookUsage::ColorLinear,
    TextureCookUsage::NormalMap,
    TextureCookUsage::Mask,
    TextureCookUsage::Ui,
];

struct Source {
    id: AssetId,
    path: String,
    default_key: String,
    importer_version: u32,
    heightfield: bool,
}

#[derive(Default)]
struct SharedTextures {
    root: PathBuf,
    cache: PathBuf,
    sources: BTreeMap<PathBuf, Source>,
    paths: BTreeMap<AssetId, String>,
    owners: BTreeMap<AssetId, String>,
    importer_versions: BTreeMap<AssetId, u32>,
    reserved_ids: BTreeSet<AssetId>,
    checked_metadata: bool,
    pending: BTreeMap<AssetId, [u8; 32]>,
    written: BTreeMap<AssetId, [u8; 32]>,
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static SHARED: RefCell<Option<SharedTextures>> = const { RefCell::new(None) };
}

/// Owns one cook's image sharing state, restoring any outer scope on drop.
pub(crate) struct Scope(Option<SharedTextures>);

impl Scope {
    /// Prepare identities before input hashing: creating an image's .meta must not invalidate
    /// the first cook's input key. Only external files within the canonical project qualify.
    /// `sidecars` are the files `sources` reference by URI.
    pub(crate) fn enter(
        project_root: &Path,
        cache: &Path,
        sources: &[PathBuf],
        sidecars: &BTreeSet<PathBuf>,
    ) -> Result<Self, CookError> {
        let root = std::fs::canonicalize(project_root)?;
        let mut state = SharedTextures {
            root,
            cache: cache.to_path_buf(),
            ..SharedTextures::default()
        };
        // A model can replace an external image with an embedded one. Its old .meta then
        // still names the image-owned id; it must not make the new private image overwrite
        // that source (or another model's image). Keep authored private remaps otherwise.
        if let Ok(Some(manifest)) = regia_asset::AssetManifest::read_from_cache(cache) {
            state.reserved_ids.extend(
                manifest
                    .entries
                    .iter()
                    .filter(|row| {
                        matches!(
                            row.type_path.as_str(),
                            "regia_asset::CookedTexture" | "regia_asset::CookedImage"
                        ) && (!row.path.contains('#') || row.path.contains("#gltf_texture/"))
                    })
                    .map(|row| row.id),
            );
        }
        let mask_cutoffs = mask_cutoffs(sources);
        for path in sidecars {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
                continue;
            }
            let Ok(canonical) = std::fs::canonicalize(path) else {
                continue;
            };
            let Ok(rel) = canonical.strip_prefix(&state.root) else {
                continue;
            };
            let rel = regia_asset::normalise_asset_path(rel);
            let canonical_ext = canonical
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            // The image's `.meta` (and the alias's, read below) obey the same project boundary as
            // the image URI: a `.meta` symlink must not read outside it. A sidecar that leaves the
            // project or does not parse is skipped here, not a failed cook: the owning model's own
            // import refuses it and names the file (`ensure_gltf_image_metas`).
            let metas_inside = [
                regia_asset::meta_path_for(&canonical),
                regia_asset::meta_path_for(path),
            ]
            .iter()
            .all(|meta| regia_core::project_path::check_under_root(&state.root, meta).is_ok());
            if !metas_inside {
                continue;
            }
            let Ok(meta) = AssetDatabase::load_or_create_meta(&canonical, &canonical_ext) else {
                continue;
            };
            let defaults = settings(project_root, &rel, &canonical_ext, meta.settings.as_deref());
            let default_usage = defaults.usage_or(usage_from_file_name(&canonical));
            let heightfield = defaults.heightfield == Some(true);
            state.sources.insert(
                canonical.clone(),
                Source {
                    id: meta.id,
                    path: rel.clone(),
                    default_key: if heightfield {
                        "heightfield".into()
                    } else {
                        effective_key(&defaults, default_usage, TextureCookQuality::High)
                    },
                    importer_version: crate::cook::importer_version_for(&canonical, &canonical_ext),
                    heightfield,
                },
            );
            // A lexical alias may have its own .meta settings. The file's identity still belongs
            // to the canonical source. Pre-register every usage for skip/cache-hit outcomes too.
            let logical_meta = crate::texture_settings::TextureImporterSettings::for_source(path);
            let logical_rel = crate::import_rules::project_rel(project_root, path).unwrap_or(rel);
            let logical = settings(
                project_root,
                &logical_rel,
                &ext,
                Some(&logical_meta.to_meta_string()),
            );
            for usage in USAGES {
                for quality in [TextureCookQuality::High, TextureCookQuality::Low] {
                    let usage = logical.usage_or(usage);
                    state.identity(&canonical, &logical, usage, quality);
                    // A skipped or restored glTF is not imported, so the variant its MASK
                    // materials ask for is registered here (ADR-17182).
                    for cutoff in mask_cutoffs.get(&canonical).into_iter().flatten() {
                        let mut masked = logical.clone();
                        if masked.derive_alpha_cutoff(usage, f32::from_bits(*cutoff)) {
                            state.identity(&canonical, &masked, usage, quality);
                        }
                    }
                }
            }
        }
        Ok(Self(SHARED.with(|s| s.borrow_mut().replace(state))))
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        SHARED.with(|s| *s.borrow_mut() = self.0.take());
    }
}

/// The cutoffs (as bits) the `MASK` materials of `sources` give each external image, by the image's
/// canonical path.
fn mask_cutoffs(sources: &[PathBuf]) -> BTreeMap<PathBuf, BTreeSet<u32>> {
    let mut out: BTreeMap<PathBuf, BTreeSet<u32>> = BTreeMap::new();
    for source in sources {
        for (image, cutoff) in crate::cook::gltf_mask_images_of(source) {
            if let Ok(canonical) = std::fs::canonicalize(image) {
                out.entry(canonical).or_default().insert(cutoff.to_bits());
            }
        }
    }
    out
}

fn settings(root: &Path, rel: &str, ext: &str, explicit: Option<&str>) -> TextureImporterSettings {
    let resolved = crate::import_rules::resolve_for_cook(root, rel, ext, explicit);
    TextureImporterSettings::from_meta_string(Some(&resolved))
}

/// Whether a referenced image explicitly requests a standalone heightfield. Resolve the same
/// rule/meta precedence as its cook, even if the image is temporarily unreadable.
pub(crate) fn standalone_is_heightfield(root: &Path, path: &Path) -> bool {
    let Some(rel) = crate::import_rules::project_rel(root, path) else {
        return false;
    };
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
        return false;
    }
    let explicit = std::fs::read(regia_asset::meta_path_for(path))
        .ok()
        .and_then(|bytes| regia_asset::MetaSidecar::from_ron(&bytes).ok())
        .and_then(|meta| meta.settings);
    settings(root, &rel, &ext, explicit.as_deref()).heightfield == Some(true)
}

/// Effective RGBA8 settings, independent of optional-field spelling and of the glTF parent.
/// Platform output/policy lives in a separate cooked directory, as for standalone image ids.
fn effective_key(
    settings: &TextureImporterSettings,
    usage: TextureCookUsage,
    quality: TextureCookQuality,
) -> String {
    let green = if usage == TextureCookUsage::NormalMap {
        settings.normal_green_or_default()
    } else {
        Default::default()
    };
    let order = if usage == TextureCookUsage::ColorLinear {
        settings.orm_channel_order_or_default()
    } else {
        Default::default()
    };
    let cutoff = settings.alpha_cutoff.filter(|v| {
        v.is_finite() && *v > 0.0 && *v <= 1.0 && crate::alpha_coverage::coverage_channel(usage).is_some()
    });
    format!(
        "v1;usage={usage:?};max={:?};compress={};quality={:?};stream={};min={};green={:?};orm={:?};cutoff={:?}",
        settings.max_size.filter(|n| *n > 0),
        settings.compress(),
        settings.quality_or(quality),
        settings.stream.unwrap_or(true),
        settings.stream_min_px.unwrap_or(0),
        green,
        order,
        cutoff.map(f32::to_bits)
    )
}

impl SharedTextures {
    fn reserve_metadata_ids(&mut self) {
        if self.checked_metadata {
            return;
        }
        self.checked_metadata = true;
        // Clean checkouts have .meta ownership but no manifest. Primary asset ids never
        // belong to a private texture; repeated texture ids in model metadata came from a
        // shared image and must become private again if those images are now embedded.
        let mut texture_ids = BTreeSet::new();
        for source in AssetDatabase::discover_sources(&self.root.join("assets")) {
            let Ok(bytes) = std::fs::read(regia_asset::meta_path_for(&source)) else {
                continue;
            };
            let Ok(meta) = regia_asset::MetaSidecar::from_ron(&bytes) else {
                continue;
            };
            self.reserved_ids.insert(meta.id);
            for sub in &meta.sub_assets {
                if sub
                    .path
                    .strip_prefix("texture/")
                    .is_some_and(|index| index.parse::<usize>().is_ok())
                    && !texture_ids.insert(sub.id)
                {
                    self.reserved_ids.insert(sub.id);
                }
            }
        }
    }

    fn identity(
        &mut self,
        canonical: &Path,
        settings: &TextureImporterSettings,
        usage: TextureCookUsage,
        quality: TextureCookQuality,
    ) -> Option<AssetId> {
        let source = self.sources.get(canonical)?;
        let key = effective_key(settings, usage, quality);
        let (id, path) = if key == source.default_key {
            (source.id, source.path.clone())
        } else {
            let sub = variant_label(&key);
            (
                AssetId::sub_asset(source.id, &sub),
                format!("{}#{sub}", source.path),
            )
        };
        self.paths.insert(id, path);
        self.owners.insert(id, source.path.clone());
        self.importer_versions.insert(id, source.importer_version);
        Some(id)
    }
}

/// The sub-asset label of the variant whose effective settings key is `key`.
fn variant_label(key: &str) -> String {
    format!("{VARIANT}{}", blake3::hash(key.as_bytes()).to_hex())
}

/// The image path of a shared-texture variant identity `<image>#gltf_texture/<hash>`, spelled as
/// `SharedTextures::identity` writes it with `variant_label`: `<hash>` is 64 lowercase hex digits
/// (a BLAKE3 digest of the effective settings) and `<image>` ends in a sharable image extension.
/// Every other path, including a `#gltf_texture/` suffix of the wrong length, case or shape, is
/// `None`. The image part is returned unchecked; callers judge it as an authored file name.
pub(crate) fn variant_source(path: &str) -> Option<&str> {
    let (source, label) = path.split_once('#')?;
    let hash = label.strip_prefix(VARIANT)?;
    let hash_ok =
        hash.len() == VARIANT_HASH_LEN && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let (stem, ext) = source.rsplit_once('.')?;
    let image_ok = !stem.is_empty()
        && !stem.ends_with('/')
        && IMAGE_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known));
    (hash_ok && image_ok).then_some(source)
}

/// The shared image's importer revision, independent of which model writes it first.
pub(crate) fn importer_version(id: AssetId) -> Option<u32> {
    SHARED.with(|s| s.borrow().as_ref()?.importer_versions.get(&id).copied())
}

/// Image sources whose registry records a live cook can update outside its model paths.
pub(crate) fn source_paths() -> Vec<String> {
    SHARED.with(|s| {
        s.borrow().as_ref().map_or_else(Vec::new, |state| {
            state.sources.values().map(|s| s.path.clone()).collect()
        })
    })
}

/// A canonical side input's project-relative spelling for relocation-stable cook hashes.
pub(crate) fn project_relative_path(path: &Path) -> Option<String> {
    SHARED.with(|s| crate::import_rules::project_rel(&s.borrow().as_ref()?.root, path))
}

/// A shared id only for a prepared external image within this cook's project.
pub(crate) fn identity(
    image: &gltf::Image<'_>,
    base: Option<&Path>,
    settings: &TextureImporterSettings,
    usage: TextureCookUsage,
    quality: TextureCookQuality,
) -> Option<AssetId> {
    let gltf::image::Source::Uri { uri, .. } = image.source() else {
        return None;
    };
    if uri.starts_with("data:") {
        return None;
    }
    let path = base?.join(crate::gltf_import::decode_gltf_uri(uri)?);
    let canonical = std::fs::canonicalize(path).ok()?;
    SHARED.with(|s| {
        s.borrow_mut()
            .as_mut()?
            .identity(&canonical, settings, usage, quality)
    })
}

/// Preserve private remaps, but release a former external image's shared identity when the
/// current image no longer qualifies for sharing (for example, after embedding it).
pub(crate) fn private_id(parent: AssetId, path: &str) -> AssetId {
    let previous = crate::subasset_remap::sub_id(parent, path);
    let derived = AssetId::sub_asset(parent, path);
    if previous == derived {
        return previous;
    }
    let was_shared = SHARED.with(|s| {
        let mut shared = s.borrow_mut();
        let Some(state) = shared.as_mut() else {
            return false;
        };
        if state.reserved_ids.contains(&previous) || state.paths.contains_key(&previous) {
            return true;
        }
        // Only an unrecognized stored remap needs the clean-checkout fallback. Ordinary
        // imports and incremental cooks do not scan every source's metadata again.
        state.reserve_metadata_ids();
        state.reserved_ids.contains(&previous)
    });
    if was_shared { derived } else { previous }
}

/// Reuse only files this cook finished writing with the same fitted pixels. The source can be
/// edited while cooking, so path/settings alone are not enough. No texture-sized memory cache.
pub(crate) fn cached(id: AssetId, width: u32, height: u32, pixels: &[u8]) -> Option<(String, Vec<u8>)> {
    SHARED.with(|s| {
        let mut shared = s.borrow_mut();
        let state = shared.as_mut()?;
        if !state.paths.contains_key(&id) {
            return None;
        }
        let mut hash = blake3::Hasher::new();
        hash.update(&width.to_le_bytes());
        hash.update(&height.to_le_bytes());
        hash.update(pixels);
        let hash = *hash.finalize().as_bytes();
        state.pending.insert(id, hash);
        if state.written.get(&id) != Some(&hash) {
            return None;
        }
        // A missing or invalid output must be replaced after the caller re-encodes it.
        state.written.remove(&id);
        let bytes = regia_asset::cook_set::read(&state.cache.join(cooked_file_name(id))).ok()?;
        let (header, payload) = regia_asset::decode_cooked_file(&bytes).ok()?;
        let ty = if header.type_tag == regia_asset::AssetTypeTag::texture().0 {
            "regia_asset::CookedTexture"
        } else if header.type_tag == regia_core::id::TypePathHash::of("regia_asset::CookedImage") {
            "regia_asset::CookedImage"
        } else {
            return None;
        };
        if header.asset_id != id {
            return None;
        }
        state.written.insert(id, hash);
        Some((ty.into(), payload.to_vec()))
    })
}

/// A file with this input has already been published during this cook.
pub(crate) fn already_written(id: AssetId) -> bool {
    SHARED.with(|s| {
        s.borrow().as_ref().is_some_and(|state| {
            state
                .pending
                .get(&id)
                .is_some_and(|hash| state.written.get(&id) == Some(hash))
                && regia_asset::cook_set::is_file(&state.cache.join(cooked_file_name(id)))
        })
    })
}

/// Record success only after the atomic cooked-file write.
pub(crate) fn written(id: AssetId) {
    SHARED.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut()
            && let Some(hash) = state.pending.get(&id)
        {
            state.written.insert(id, *hash);
        }
    });
}

/// Publish one row per shared image, including outcomes restored from importer/shared caches.
/// Remove retired variants only when no surviving cooked asset references them, including in live cooks.
pub(crate) fn publish(manifest: &mut BTreeMap<String, ManifestEntry>) -> Vec<String> {
    SHARED.with(|s| {
        let shared = s.borrow();
        let Some(state) = shared.as_ref() else {
            return Vec::new();
        };
        publish_manifest(state, manifest)
    })
}

fn publish_manifest(state: &SharedTextures, manifest: &mut BTreeMap<String, ManifestEntry>) -> Vec<String> {
    let source_paths: BTreeSet<&str> = state
        .sources
        .values()
        .filter(|s| !s.heightfield)
        .map(|s| s.path.as_str())
        .collect();
    let dependencies: BTreeSet<AssetId> = manifest
        .values()
        .filter_map(|row| {
            crate::registry_build::read_cooked_header(&state.cache.join(cooked_file_name(row.id)))
        })
        .flat_map(|header| header.dependencies)
        .collect();
    let mut used: BTreeMap<String, BTreeSet<AssetId>> = BTreeMap::new();
    let mut replacements = BTreeMap::new();
    manifest.retain(|path, row| {
        // A removed heightfield opt-in must retire the old standalone row, including when
        // every current glTF view uses a non-default texture variant.
        if source_paths.contains(path.as_str()) && row.type_path == "regia_asset::Heightfield" {
            return false;
        }
        let shared_row = matches!(
            row.type_path.as_str(),
            "regia_asset::CookedTexture" | "regia_asset::CookedImage"
        );
        if shared_row
            && (source_paths.contains(path.as_str()) || path.contains("#gltf_texture/"))
            && !dependencies.contains(&row.id)
        {
            return false;
        }
        if let Some(canonical) = state.paths.get(&row.id) {
            let mut entry = row.clone();
            entry.path.clone_from(canonical);
            // A newly imported/restored model row wins over the previous canonical row,
            // especially when an image changes between RGBA8 and compressed texture types.
            if path == canonical {
                replacements.entry(canonical.clone()).or_insert(entry);
            } else {
                replacements.insert(canonical.clone(), entry);
            }
            if let Some(owner) = state.owners.get(&row.id) {
                used.entry(owner.clone()).or_default().insert(row.id);
            }
            return false;
        }
        true
    });
    for row in replacements.into_values() {
        manifest.insert(row.path.clone(), row);
    }
    let mut warnings: Vec<String> = used.into_iter().filter(|(_, ids)| ids.len() > 1).map(|(source, ids)| {
        format!("shared_texture_settings: {source} has {} different effective texture settings; keeping separate cooked ids: {}",
            ids.len(), ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))
    }).collect();
    // An image only models read is cooked under the settings they ask for. An asset that names the
    // image itself then finds no cooked file, and nothing else reports it.
    let published: BTreeSet<AssetId> = manifest.values().map(|row| row.id).collect();
    warnings.extend(
        state
            .sources
            .values()
            .filter(|s| dependencies.contains(&s.id) && !published.contains(&s.id))
            .map(|s| {
                format!(
                    "shared_texture_unowned: an asset reads {} by its own id, but every model that uses the image \
                     cooks it with other settings, so that id has no cooked file. Set those settings in the image's \
                     .meta (for a MASK material's coverage, `alpha_cutoff`: its cutoff, or 0 for plain mips)",
                    s.path
                )
            }),
    );
    for warning in &warnings {
        tracing::warn!(target: "regia_asset_pipeline", "{warning}");
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every label the importer generates is accepted by `variant_source`, which returns the
    /// image path, so the naming check and the producer agree on one grammar.
    #[test]
    fn variant_source_accepts_every_generated_label() {
        let settings = TextureImporterSettings::default();
        for usage in USAGES {
            for quality in [TextureCookQuality::High, TextureCookQuality::Low] {
                let label = variant_label(&effective_key(&settings, usage, quality));
                for image in ["assets/T_Seat_ORM_eb86c434.png", "assets/a/b.JPEG", "x.webp"] {
                    let path = format!("{image}#{label}");
                    assert_eq!(variant_source(&path), Some(image), "{path}");
                }
            }
        }
    }

    /// An asset that names an image's own id is reported when only a variant of the image is
    /// cooked, and not when the image's own cook is there.
    #[test]
    fn an_unpublished_image_id_that_an_asset_reads_is_reported() {
        let cache = regia_test_utils::unique_temp_dir("shared-texture-unowned");
        let (image, material) = (AssetId::new_random(), AssetId::new_random());
        let header = regia_asset::CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: regia_core::id::TypePathHash::of("regia_asset::CookedStandardMaterial"),
            asset_id: material,
            importer_version: 1,
            dependencies: vec![image],
            payload_len: 0,
        };
        let bytes = regia_asset::encode_cooked_file(&header, &[]).expect("cooked file");
        std::fs::write(cache.join(cooked_file_name(material)), bytes).expect("write");
        let mut state = SharedTextures {
            cache: cache.clone(),
            ..SharedTextures::default()
        };
        state.sources.insert(
            cache.join("leaves.png"),
            Source {
                id: image,
                path: "assets/leaves.png".into(),
                default_key: String::new(),
                importer_version: 1,
                heightfield: false,
            },
        );
        let row = |path: &str, id, type_path: &str| ManifestEntry {
            path: path.into(),
            id,
            type_path: type_path.into(),
        };
        let mut manifest = BTreeMap::new();
        manifest.insert(
            "assets/m.material.ron".to_owned(),
            row(
                "assets/m.material.ron",
                material,
                "regia_asset::CookedStandardMaterial",
            ),
        );
        let warnings = publish_manifest(&state, &mut manifest);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("shared_texture_unowned: an asset reads assets/leaves.png "),
            "{warnings:?}"
        );
        manifest.insert(
            "assets/leaves.png".to_owned(),
            row("assets/leaves.png", image, "regia_asset::CookedTexture"),
        );
        assert_eq!(publish_manifest(&state, &mut manifest), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn variant_source_refuses_other_spellings() {
        let label = variant_label("k");
        for path in [
            "assets/a.png".to_owned(),
            format!("assets/a.png#{}", &label[..label.len() - 1]),
            format!("assets/a.png#{label}0"),
            format!("assets/a.png#{}", label.to_ascii_uppercase()),
            format!("assets/a.ron#{label}"),
            format!("assets/.png#{label}"),
            format!("assets/#{label}"),
            format!("#{label}"),
            format!("assets/a.png#texture/{}", &label[VARIANT.len()..]),
        ] {
            assert_eq!(variant_source(&path), None, "{path}");
        }
    }
}
