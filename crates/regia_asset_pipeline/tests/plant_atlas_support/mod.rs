// SPDX-License-Identifier: MPL-2.0
//! Shared by the plant impostor atlas tests: starter plants, a small project folder with a leaf
//! sheet, and edits to the JSON chunk of an exported file.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regia_asset_pipeline::plant_export::write_job_to;
use regia_procgen::exec::StaticSnapshot;
use regia_procgen::plant::{ExportJob, starter};
use regia_procgen::{CancelToken, Evaluator, ProcGraph, ProcNodeRegistry, RunInputs, SettingValue};
use serde_json::Value;

/// The starter plants the switch distance is measured on.
pub const SAMPLE_PLANTS: [&str; 3] = ["broadleaf", "bush", "conifer"];

/// The export job of starter `name`; `growth_steps` overrides the graph's own setting.
pub fn job(name: &str, growth_steps: Option<i32>) -> ExportJob {
    let text = starter(&format!("starter/plant_{name}.pgraph.ron")).expect("starter ships");
    run_graph(text, growth_steps)
}

fn run_graph(text: &str, growth_steps: Option<i32>) -> ExportJob {
    let graph = ProcGraph::from_ron(text).expect("parses");
    let overrides = growth_steps
        .map(|n| ("growth_steps".to_string(), SettingValue::Int(n.into())))
        .into_iter()
        .collect();
    let compiled = graph
        .compile_with(&ProcNodeRegistry::with_builtins(), &overrides)
        .expect("compiles");
    let inputs = RunInputs::new(Arc::new(StaticSnapshot::default()), 7);
    let run = Evaluator::new()
        .run(&compiled, &inputs, &CancelToken::new())
        .expect("runs");
    run.exports().first().cloned().expect("one export job")
}

/// A young broadleaf plant.
pub fn small_job() -> ExportJob {
    job("broadleaf", Some(7))
}

/// The young broadleaf plant with leaves 1.0 to 1.4 m long. The starter's own leaves (8 to 14 cm)
/// are smaller than a capture texel (15 cm), so each texel holds the mean of a whole leaf; here half
/// a leaf spans several texels and the captures resolve the sheet.
pub fn large_leaf_job() -> ExportJob {
    let text = starter("starter/plant_broadleaf.pgraph.ron").expect("starter ships");
    let own_size = "size_m: [0.08, 0.14]";
    assert!(text.contains(own_size), "the starter's leaf size moved");
    run_graph(&text.replace(own_size, "size_m: [1.0, 1.4]"), Some(7))
}

/// A young broadleaf plant exported outside a project.
pub fn small_plant() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let path = regia_test_utils::unique_temp_dir("plant_atlas").join("plant.glb");
        write_job_to(&small_job(), &path).expect("writes");
        std::fs::read(&path).expect("reads back")
    })
}

/// A project folder whose leaf material has a sheet painted by `leaf` (u, v in 0..1).
pub fn project_with_leaf(leaf: impl Fn(f32, f32) -> [u8; 4]) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir("plant_atlas_project");
    let dir = root.join("materials");
    std::fs::create_dir_all(&dir).expect("materials folder");
    std::fs::write(root.join(regia_core::brand::MANIFEST_FILE), "").expect("manifest");
    let side = 64u32;
    image::RgbaImage::from_fn(side, side, |x, y| {
        image::Rgba(leaf(
            (x as f32 + 0.5) / side as f32,
            (y as f32 + 0.5) / side as f32,
        ))
    })
    .save(dir.join("leaf.png"))
    .expect("leaf sheet");
    std::fs::write(
        dir.join("default_leaf.material.ron"),
        r#"(
    format_version: 5,
    name: "Leaf",
    shader: Standard,
    render_state: (alpha_mode: mask, alpha_cutoff: 0.5),
    base: (
        base_color: (1.0, 1.0, 1.0, 1.0),
        roughness: 0.8,
        base_color_map: Some("materials/leaf.png"),
    ),
)
"#,
    )
    .expect("leaf material");
    root
}

/// The young plant exported into the project at `root`.
pub fn export_into(root: &Path) -> Vec<u8> {
    export_job_into(&small_job(), root)
}

/// `job` exported into the project at `root`.
pub fn export_job_into(job: &ExportJob, root: &Path) -> Vec<u8> {
    let path = root.join("plants/plant.glb");
    std::fs::create_dir_all(root.join("plants")).expect("plants folder");
    write_job_to(job, &path).expect("writes");
    std::fs::read(&path).expect("reads back")
}

/// The JSON chunk of a binary glTF file.
pub fn json_of(glb: &[u8]) -> Value {
    let len = u32::from_le_bytes([glb[12], glb[13], glb[14], glb[15]]) as usize;
    serde_json::from_slice(&glb[20..20 + len]).expect("JSON chunk")
}

/// The file with `edit` applied to its JSON chunk.
pub fn with_json(glb: &[u8], edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let len = u32::from_le_bytes([glb[12], glb[13], glb[14], glb[15]]) as usize;
    let mut root = json_of(glb);
    edit(&mut root);
    let mut text = serde_json::to_vec(&root).expect("JSON");
    text.resize(text.len().next_multiple_of(4), b' ');
    let rest = &glb[20 + len..];
    let mut out = glb[..8].to_vec();
    out.extend(((20 + text.len() + rest.len()) as u32).to_le_bytes());
    out.extend((text.len() as u32).to_le_bytes());
    out.extend(&glb[16..20]);
    out.extend(text);
    out.extend(rest);
    out
}

/// The `regia_impostor` block of the file's JSON.
pub fn extras_of(root: &mut Value) -> &mut Value {
    root["nodes"]
        .as_array_mut()
        .expect("nodes")
        .iter_mut()
        .find_map(|n| n.get_mut("extras")?.get_mut("regia_impostor"))
        .expect("a node with the block")
}

/// The file as the exporter wrote it before the block had a version.
pub fn as_version_1(glb: &[u8]) -> Vec<u8> {
    with_json(glb, |root| {
        let extras = extras_of(root).as_object_mut().expect("an object");
        for field in ["version", "layout", "switch_distance_m"] {
            extras.remove(field);
        }
    })
}
