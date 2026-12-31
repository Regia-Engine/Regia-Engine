// SPDX-License-Identifier: MPL-2.0
//! `.matgraph.ron` and `.matinst.ron` → [`regia_matgraph::CookedMaterialGraph`].
//!
//! The cook resolves an instance's parent and every `.matfunc.ron` the graph calls, compiles
//! the permutation (the instance's static switches, or the graph's defaults), validates the
//! generated code in every host shader, and stores the code with the parameter block and the
//! texture bindings. Each texture is cooked once more as an RGBA8 sub-asset of its image
//! (`<image path>#rgba8`, shared by every graph that samples it), because the forward pass's
//! material slots upload RGBA8 with their own mip chain. A shipped game therefore loads a
//! graph without compiling it. The cache key covers the parent, the function files and the
//! images, so editing any of them recooks the graph.

use std::path::Path;

use regia_asset::{
    AssetId, COOKED_FORMAT_VERSION, CookedHeader, ManifestEntry, cooked_file_name, encode_cooked_file,
    pack_importer_version,
};
use regia_matgraph::{
    COOKED_MATGRAPH_TYPE_PATH, CookedMaterialGraph, MATGRAPH_FORMAT_VERSION, MATINST_FORMAT_VERSION,
    MaterialGraph, MaterialInstance,
};

use crate::cook::CookError;
use crate::db::AssetDatabase;

/// Sub-asset path suffix of a graph texture's RGBA8 cook.
pub(crate) const RGBA8_SUFFIX: &str = "rgba8";

/// True for a material function file (cooked as part of the graphs that call it).
pub(crate) fn is_material_function(source: &Path) -> bool {
    source
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| crate::cook::name_ends_with(n, ".matfunc.ron"))
}

/// True for a material layer file (cooked as part of the stacked graphs that reference it).
pub(crate) fn is_material_layer(source: &Path) -> bool {
    source
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| crate::cook::name_ends_with(n, ".matlayer.ron"))
}

/// What [`cook_matgraph`] produced.
pub(crate) struct MatgraphCook {
    pub importer: String,
    pub settings_hash: [u8; 32],
    pub id: AssetId,
    pub payload: Vec<u8>,
    pub sub_manifest: Vec<ManifestEntry>,
}

fn read_text(project_root: &Path, path: &str) -> Result<String, CookError> {
    let full = crate::cook::join_in_project(project_root, path)
        .map_err(|e| CookError::MaterialGraph(format!("{path}: {e}")))?;
    std::fs::read_to_string(full).map_err(|e| CookError::MaterialGraph(format!("{path}: {e}")))
}

/// Merges `own` (the instance cooked from `source`) with its `.matinst.ron` parents through
/// [`regia_matgraph::instance::resolve_chain`] (ADR-10485; RF-024, ADR-10615): the result's `parent` is the
/// chain's graph and its overrides are every level's, the child's winning. Each parent instance's
/// text is hashed into `deps`, so editing one recooks the child. Parent paths are project-relative,
/// as the graph parent always was.
fn resolve_instance_chain(
    own: &MaterialInstance,
    source: &Path,
    project_root: &Path,
    deps: &mut blake3::Hasher,
) -> Result<MaterialInstance, CookError> {
    // The start's own path as the chain spells paths (project-relative, `/`), so a parent that
    // names it back is `instance_cycle` without a second read.
    let start_path = source
        .strip_prefix(project_root)
        .unwrap_or(source)
        .to_string_lossy()
        .replace('\\', "/");
    let mut failure = None;
    let resolved = regia_matgraph::instance::resolve_chain(own, &start_path, &mut |path| {
        let read = read_text(project_root, path).and_then(|text| {
            deps.update(path.as_bytes());
            deps.update(text.as_bytes());
            MaterialInstance::from_ron(&text).map_err(|e| CookError::MaterialGraph(format!("{path}: {e}")))
        });
        read.map_err(|err| {
            let message = err.to_string();
            failure.get_or_insert(err);
            regia_matgraph::InstanceError::Parent {
                path: path.to_string(),
                message,
            }
        })
    });
    match (resolved, failure) {
        (Ok(merged), _) => Ok(merged),
        // The loader's own error (a missing or unparsable parent) reads as it did for a graph.
        (Err(regia_matgraph::InstanceError::Parent { .. }), Some(err)) => Err(err),
        (Err(err), _) => Err(CookError::MaterialGraph(format!("{}: {err}", err.code()))),
    }
}

/// Cooks one graph (`instance == false`) or instance source.
pub(crate) fn cook_matgraph(
    source: &Path,
    bytes: &[u8],
    project_root: &Path,
    cache_dir: &Path,
    instance: bool,
) -> Result<MatgraphCook, CookError> {
    let importer = if instance { "matinst_ron" } else { "matgraph_ron" };
    let meta = AssetDatabase::load_or_create_meta(source, importer).map_err(CookError::Db)?;
    let text = std::str::from_utf8(bytes).map_err(|e| CookError::MaterialGraph(format!("not UTF-8: {e}")))?;
    // Everything the cooked bytes depend on besides the source itself.
    let mut deps = blake3::Hasher::new();
    deps.update(&MATGRAPH_FORMAT_VERSION.to_le_bytes());
    deps.update(&MATINST_FORMAT_VERSION.to_le_bytes());
    deps.update(&regia_matgraph::COOKED_MATGRAPH_VERSION.to_le_bytes());
    let (mut graph, inst) = if instance {
        let own = MaterialInstance::from_ron(text).map_err(|e| CookError::MaterialGraph(e.to_string()))?;
        let inst = resolve_instance_chain(&own, source, project_root, &mut deps)?;
        let parent = read_text(project_root, &inst.parent)?;
        deps.update(parent.as_bytes());
        let graph = MaterialGraph::from_ron(&parent)
            .map_err(|e| CookError::MaterialGraph(format!("{}: {e}", inst.parent)))?;
        (graph, Some(inst))
    } else {
        let graph = MaterialGraph::from_ron(text).map_err(|e| CookError::MaterialGraph(e.to_string()))?;
        (graph, None)
    };
    graph
        .resolve_function_files(&mut |path| {
            let full = crate::cook::join_in_project(project_root, path)?;
            let text = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
            deps.update(text.as_bytes());
            Ok(text)
        })
        .map_err(|e| CookError::MaterialGraph(e.to_string()))?;
    if !graph.layers.is_empty() {
        let composed = regia_matgraph::compose_layer_stack(
            &graph,
            &mut |path| {
                let full = crate::cook::join_in_project(project_root, path)
                    .map_err(regia_matgraph::LayerReadError::Io)?;
                match std::fs::read_to_string(&full) {
                    Ok(text) => {
                        deps.update(path.as_bytes());
                        deps.update(text.as_bytes());
                        Ok(text)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        Err(regia_matgraph::LayerReadError::NotFound(path.to_string()))
                    }
                    Err(e) => Err(regia_matgraph::LayerReadError::Io(e.to_string())),
                }
            },
            &regia_matgraph::LayerComposeOptions::default(),
        )
        .map_err(|errs| {
            let msg = errs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            CookError::MaterialGraph(msg)
        })?;
        graph = composed.graph;
    }
    // Code nodes' `#include` files (ADR-7852): a missing one fails the compile on its line.
    graph.resolve_code_includes(&mut |name| {
        let path = regia_matgraph::code::include_path(project_root, name)
            .ok_or_else(|| format!("bad include name `{name}`"))?;
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        deps.update(name.as_bytes());
        deps.update(text.as_bytes());
        Ok(text)
    });
    cook_graph(
        graph,
        inst.as_ref(),
        importer,
        meta.id,
        deps,
        project_root,
        cache_dir,
    )
}

/// Cooks a loaded graph (`instance` overrides it): compiles and validates the permutation and
/// cooks every texture it samples as an RGBA8 sub-asset. `deps` already hashes everything the
/// graph was built from besides the source bytes; the texture bytes and ids are added here. The
/// `.mtlx` importer cooks its result through this too.
pub(crate) fn cook_graph(
    graph: MaterialGraph,
    instance: Option<&MaterialInstance>,
    importer: &str,
    id: AssetId,
    mut deps: blake3::Hasher,
    project_root: &Path,
    cache_dir: &Path,
) -> Result<MatgraphCook, CookError> {
    let mut sub_manifest = Vec::new();
    let mut failure = None;
    let cooked = CookedMaterialGraph::cook(&graph, instance, &mut |path| match cook_rgba8(
        project_root,
        cache_dir,
        path,
        &mut deps,
    ) {
        Ok(entry) => {
            let id = entry.id;
            if !sub_manifest.iter().any(|e: &ManifestEntry| e.id == id) {
                sub_manifest.push(entry);
            }
            Some(id)
        }
        Err(err) => {
            failure.get_or_insert(err);
            None
        }
    })
    .map_err(|e| CookError::MaterialGraph(e.to_string()))?;
    if let Some(err) = failure {
        return Err(err);
    }
    let payload = cooked
        .to_postcard()
        .map_err(|e| CookError::MaterialGraph(e.to_string()))?;
    Ok(MatgraphCook {
        importer: importer.to_string(),
        settings_hash: *deps.finalize().as_bytes(),
        id,
        payload,
        sub_manifest,
    })
}

/// Cooks `path` (a project-relative image) as an RGBA8 sub-asset of the image.
fn cook_rgba8(
    project_root: &Path,
    cache_dir: &Path,
    path: &str,
    deps: &mut blake3::Hasher,
) -> Result<ManifestEntry, CookError> {
    let source = crate::cook::join_in_project(project_root, path)
        .map_err(|e| CookError::MaterialGraph(format!("texture {path}: {e}")))?;
    let bytes =
        std::fs::read(&source).map_err(|e| CookError::MaterialGraph(format!("texture {path}: {e}")))?;
    deps.update(blake3::hash(&bytes).as_bytes());
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let image_meta = AssetDatabase::load_or_create_meta(&source, &ext).map_err(CookError::Db)?;
    let id = AssetId::sub_asset(image_meta.id, RGBA8_SUFFIX);
    // The cooked graph embeds this id: a regenerated `.meta` (new id) must change the key, or
    // the graph would keep naming the dead id.
    deps.update(id.to_string().as_bytes());
    let image = crate::import_png_rgba8(&bytes).map_err(CookError::Import)?;
    let payload = image.to_postcard().map_err(CookError::Postcard)?;
    let type_path = "regia_asset::CookedImage";
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: regia_core::id::TypePathHash::of(type_path),
        asset_id: id,
        importer_version: pack_importer_version(1, 0, 0),
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    let file = encode_cooked_file(&header, &payload).map_err(CookError::Cooked)?;
    crate::cook_ledger::write_atomic(&cache_dir.join(cooked_file_name(id)), &file)?;
    Ok(ManifestEntry {
        path: format!("{path}#{RGBA8_SUFFIX}"),
        id,
        type_path: type_path.to_string(),
    })
}

/// The cooked type path (manifest and header).
pub(crate) fn type_path() -> String {
    COOKED_MATGRAPH_TYPE_PATH.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRAPH: &str = r#"(
        format_version: 2,
        name: "base",
        params: [(name: "tint", value: Color((0.5, 0.5, 0.5))), (name: "rough", value: Float(0.7))],
        nodes: { "tint": Param("tint"), "r": Param("rough") },
        output: (base_color: Some("tint"), roughness: Some("r")),
    )"#;

    fn write(root: &Path, rel: &str, text: &str) -> std::path::PathBuf {
        let path = root.join(rel);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).expect("dir");
        }
        std::fs::write(&path, text).expect("write");
        path
    }

    fn cook_instance(root: &Path, rel: &str) -> Result<CookedMaterialGraph, CookError> {
        let source = root.join(rel);
        let bytes = std::fs::read(&source).expect("source");
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).expect("cache");
        let cooked = cook_matgraph(&source, &bytes, root, &cache, true)?;
        Ok(CookedMaterialGraph::from_postcard(&cooked.payload).expect("payload"))
    }

    /// RF-024 (ADR-10615): an instance whose parent is another instance cooks through
    /// `resolve_chain`: the child's override wins, the parent instance's fills the rest, and the
    /// graph is the chain's root. Reading the parent instance as a graph would fail the cook.
    #[test]
    fn an_instance_of_an_instance_cooks_with_both_levels_overrides() {
        let root = regia_test_utils::unique_temp_dir("matgraph-cook-chain");
        write(&root, "assets/m/base.matgraph.ron", GRAPH);
        write(
            &root,
            "assets/m/warm.matinst.ron",
            r#"(format_version: 3, parent: "assets/m/base.matgraph.ron",
                params: { "tint": Color((1.0, 0.0, 0.0)), "rough": Float(0.9) })"#,
        );
        write(
            &root,
            "assets/m/warm_wet.matinst.ron",
            r#"(format_version: 3, parent: "assets/m/warm.matinst.ron",
                params: { "rough": Float(0.1) })"#,
        );
        let cooked = cook_instance(&root, "assets/m/warm_wet.matinst.ron").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            cooked.params[1],
            [1.0, 0.0, 0.0, 0.0],
            "the parent instance's tint"
        );
        assert_eq!(
            cooked.params[2],
            [0.1, 0.0, 0.0, 0.0],
            "the child's roughness wins"
        );
        assert_eq!(cooked.name, "assets/m/base.matgraph.ron", "the chain's graph");

        // Editing the parent instance changes the cook key (its text is a dependency).
        let source = root.join("assets/m/warm_wet.matinst.ron");
        let bytes = std::fs::read(&source).expect("source");
        let cache = root.join("cache");
        let before = cook_matgraph(&source, &bytes, &root, &cache, true)
            .expect("cook")
            .settings_hash;
        write(
            &root,
            "assets/m/warm.matinst.ron",
            r#"(format_version: 3, parent: "assets/m/base.matgraph.ron",
                params: { "tint": Color((0.0, 1.0, 0.0)) })"#,
        );
        let after = cook_matgraph(&source, &bytes, &root, &cache, true)
            .expect("cook")
            .settings_hash;
        assert_ne!(before, after, "a parent instance edit recooks the child");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// PO-191: a two-deep instance cooks through `resolve_chain` for its static switches too. The
    /// parent instance's switch picks the child's permutation (the child sets none), a child's own
    /// switch wins over the parent's, and the cooked version stays [`regia_matgraph::COOKED_MATGRAPH_VERSION`]
    /// (no version step for the chain).
    #[test]
    fn instance_of_instance_cook_calls_resolve_chain() {
        let root = regia_test_utils::unique_temp_dir("matgraph-cook-chain-switch");
        write(
            &root,
            "assets/m/pick.matgraph.ron",
            r#"(
                format_version: 6,
                name: "pick",
                switches: [(name: "warm", default: false)],
                nodes: {
                    "red": Vec3((1.0, 0.0, 0.0)),
                    "blue": Vec3((0.0, 0.0, 1.0)),
                    "pick": Switch(switch: "warm", on: "red", off: "blue"),
                },
                output: (base_color: Some("pick")),
            )"#,
        );
        write(
            &root,
            "assets/m/warm.matinst.ron",
            r#"(format_version: 3, parent: "assets/m/pick.matgraph.ron", switches: { "warm": true })"#,
        );
        write(
            &root,
            "assets/m/warm_kid.matinst.ron",
            r#"(format_version: 3, parent: "assets/m/warm.matinst.ron")"#,
        );
        write(
            &root,
            "assets/m/cold_kid.matinst.ron",
            r#"(format_version: 3, parent: "assets/m/warm.matinst.ron", switches: { "warm": false })"#,
        );
        let graph = cook_matgraph(
            &root.join("assets/m/pick.matgraph.ron"),
            &std::fs::read(root.join("assets/m/pick.matgraph.ron")).expect("graph"),
            &root,
            &root.join("cache"),
            false,
        )
        .map(|c| CookedMaterialGraph::from_postcard(&c.payload).expect("payload"))
        .unwrap_or_else(|e| panic!("{e}"));
        let warm = cook_instance(&root, "assets/m/warm_kid.matinst.ron").unwrap_or_else(|e| panic!("{e}"));
        let cold = cook_instance(&root, "assets/m/cold_kid.matinst.ron").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(graph.switches.get("warm"), Some(&false), "the graph's default");
        assert_eq!(
            warm.switches.get("warm"),
            Some(&true),
            "the parent instance's switch reaches the child"
        );
        assert_eq!(
            cold.switches.get("warm"),
            Some(&false),
            "the child's own switch wins"
        );
        assert_ne!(
            warm.surface_wgsl, graph.surface_wgsl,
            "the parent's switch picks another permutation"
        );
        assert_eq!(
            cold.surface_wgsl, graph.surface_wgsl,
            "off is the default permutation"
        );
        for cooked in [&graph, &warm, &cold] {
            assert_eq!(cooked.version, regia_matgraph::COOKED_MATGRAPH_VERSION);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A ring of instances is refused with the chain's code, not a parse error of an instance as a
    /// graph.
    #[test]
    fn an_instance_ring_fails_the_cook_with_instance_cycle() {
        let root = regia_test_utils::unique_temp_dir("matgraph-cook-ring");
        write(
            &root,
            "assets/a.matinst.ron",
            r#"(format_version: 3, parent: "assets/b.matinst.ron")"#,
        );
        write(
            &root,
            "assets/b.matinst.ron",
            r#"(format_version: 3, parent: "assets/a.matinst.ron")"#,
        );
        let err = cook_instance(&root, "assets/a.matinst.ron")
            .err()
            .map(|e| e.to_string());
        assert!(
            err.as_deref().is_some_and(|e| e.contains("instance_cycle")),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The cooker writes version 2: two tiers that disagree are two permutations.
    #[test]
    fn kib_material_quality_permutations() {
        let root = regia_test_utils::unique_temp_dir("kib-material-quality-permutations");
        let source = write(
            &root,
            "assets/quality.matgraph.ron",
            r#"(
                format_version: 6,
                name: "quality",
                switches: [(
                    name: "detail",
                    default: false,
                    tiers: { "DesktopHigh": true, "DesktopUltra": true }
                )],
                nodes: {
                    "hi": Vec3((1.0, 0.0, 0.0)),
                    "lo": Vec3((0.0, 0.0, 1.0)),
                    "pick": Switch(switch: "detail", on: "hi", off: "lo"),
                },
                output: (base_color: Some("pick")),
            )"#,
        );
        let bytes = std::fs::read(&source).expect("source");
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).expect("cache");
        let cooked = cook_matgraph(&source, &bytes, &root, &cache, false).expect("cook");
        let decoded = regia_matgraph::CookedMaterialGraph::from_postcard(&cooked.payload).expect("payload");
        assert_eq!(decoded.version, 2);
        assert!(
            decoded.permutations.len() >= 2,
            "distinct tier sets stay distinct: {:?}",
            decoded
                .permutations
                .iter()
                .map(|perm| perm.tiers.clone())
                .collect::<Vec<_>>()
        );
        let high = decoded.permutation_for_tier("DesktopHigh").expect("high");
        let mobile = decoded.permutation_for_tier("MobileLow").expect("mobile");
        assert_ne!(high.surface_wgsl, mobile.surface_wgsl);
        assert_eq!(
            decoded.permutation_for_level("high").expect("level").surface_wgsl,
            high.surface_wgsl
        );
        assert_eq!(
            decoded.permutation_for_level("low").expect("level").surface_wgsl,
            mobile.surface_wgsl
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
