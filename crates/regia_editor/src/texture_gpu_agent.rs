// SPDX-License-Identifier: MPL-2.0
//! `asset.texture_pack_export` and `asset.texture_effects`: channel packs and texture effects
//! written as PNG files in the project (ADR-16020).
use std::path::{Path, PathBuf};

use regia_agent::extension::AgentHandler;
use regia_agent::protocol::{self, RpcError};
use regia_agent::req_path;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::texture_gpu::{
    EffectOutput, TextureBackendChoice, TextureEffect, TextureEncoding, TextureProcessor, export_effects,
    export_texpack,
};
use regia_asset_pipeline::texture_pack::plan_pack;
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const HINT: &str = "see book/agents/texture-effects.md";

/// The most texels of one image: the methods run on the editor thread.
const MAX_TEXELS: u64 = 4096 * 4096;
/// The most outputs of one `asset.texture_effects` call.
const MAX_OUTPUTS: usize = 16;

const BACKEND: ParamSchema = ParamSchema {
    name: "backend",
    kind: "string",
    required: false,
    description: "auto (default: the editor's GPU when it is a hardware adapter, else the CPU), cpu, or gpu (an error when the GPU cannot run it). The files are the same on both.",
};
const OVERWRITE: ParamSchema = ParamSchema {
    name: "overwrite",
    kind: "boolean",
    required: false,
    description: "Replace an output file that exists (default false: texture_output_exists).",
};

const PACK_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "path",
        kind: "string",
        required: true,
        description: "Project-relative .texpack.ron recipe.",
    },
    ParamSchema {
        name: "out",
        kind: "string",
        required: true,
        description: "Project-relative .png to write.",
    },
    BACKEND,
    OVERWRITE,
];

const EFFECT_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "path",
        kind: "string",
        required: true,
        description: "Project-relative source image (PNG, JPEG, TGA or BMP).",
    },
    ParamSchema {
        name: "outputs",
        kind: "array",
        required: true,
        description: "1 to 16 of {out, effects, encoding?}: out is a project-relative .png, effects an array run in order, encoding how the file stores red, green and blue (default: the source's). Effects: {effect: invert, channels?}, {effect: levels, in_black?, in_white?, out_black?, out_white?, channels?}, {effect: channels, r?, g?, b?, a?} (each r, g, b, a, luma or a number in 0..1), {effect: box_blur, radius, wrap?}. channels is a string such as rgb.",
    },
    ParamSchema {
        name: "encoding",
        kind: "string",
        required: false,
        description: "How the source stores red, green and blue: linear (default; roughness, height, masks) or srgb (base color).",
    },
    BACKEND,
    OVERWRITE,
];

pub(crate) fn methods() -> [(MethodSchema, AgentHandler); 2] {
    [
        (
            MethodSchema {
                name: "asset.texture_pack_export",
                tool: "asset_texture_pack_export",
                description: "Pack a .texpack.ron recipe (an ORM map, for example) into a PNG on the GPU or the CPU; the file is the same on both. Not an undo step. Errors carry data.reason: texture_params, texture_output_exists, texture_too_large, texture_gpu_bad_output, texture_gpu_write, texture_gpu_limit, texture_gpu_device, any texpack_* code of the recipe, path_outside_project.",
                params: PACK_PARAMS,
                result: "{path, out, width, height, backend, fallback}",
                mutating: true,
                permission: Permission::Assets,
            },
            pack,
        ),
        (
            MethodSchema {
                name: "asset.texture_effects",
                tool: "asset_texture_effects",
                description: "Run chains of texture effects on one source image and write each result as a PNG. The source is uploaded to the GPU once for all outputs, a chain stays on the GPU, and each output is read back once; transfers counts them. Nothing is written unless every output was computed. Not an undo step. Errors carry data.reason: texture_params, texture_output_exists, texture_too_large, texture_gpu_bad_effect, texture_gpu_bad_output, texture_gpu_write, texture_gpu_limit, texture_gpu_device, texpack_missing_source, texpack_decode, path_outside_project.",
                params: EFFECT_PARAMS,
                result: "{path, width, height, files:[{out, backend}], transfers:{uploads, uploads_shared, upload_bytes, dispatches, readbacks, readback_bytes}, fallback}",
                mutating: true,
                permission: Permission::Assets,
            },
            effects,
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackRequest {
    path: String,
    out: String,
    #[serde(default)]
    backend: TextureBackendChoice,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectsRequest {
    path: String,
    outputs: Vec<OutputRequest>,
    #[serde(default)]
    encoding: TextureEncoding,
    #[serde(default)]
    backend: TextureBackendChoice,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputRequest {
    out: String,
    effects: Vec<TextureEffect>,
    encoding: Option<TextureEncoding>,
}

fn error(reason: &str, message: impl Into<String>) -> RpcError {
    let mut e = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, HINT);
    if let Some(Value::Object(data)) = &mut e.data {
        data.insert("reason".into(), json!(reason));
    }
    e
}

fn request<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    serde_json::from_value(params.clone()).map_err(|e| error("texture_params", e.to_string()))
}

/// The file of the output `rel`, which another user may not hold locked and which may exist only
/// with `overwrite`.
fn output(root: &Path, rel: &str, overwrite: bool) -> Result<PathBuf, RpcError> {
    let out = req_path::project_path_in(root, "out", rel)?;
    if let Some(owner) = crate::atomic_write::locked_by_other(&out) {
        return Err(error("locked_by_other", format!("{rel} is locked by {owner}")));
    }
    if !overwrite && out.exists() {
        return Err(error(
            "texture_output_exists",
            format!("{rel} exists; pass overwrite: true to replace it"),
        ));
    }
    Ok(out)
}

fn check_size(rel: &str, width: u32, height: u32) -> Result<(), RpcError> {
    if u64::from(width) * u64::from(height) <= MAX_TEXELS {
        return Ok(());
    }
    Err(error(
        "texture_too_large",
        format!(
            "{rel} is {width}x{height}; the editor method takes at most {MAX_TEXELS} texels, `regia assets` takes more"
        ),
    ))
}

/// A processor on the editor's own device, or on the CPU in an editor without one.
fn processor(world: &World, choice: TextureBackendChoice) -> Result<TextureProcessor, RpcError> {
    match world.get_resource::<regia_render::RenderDevice>() {
        Some(device) => Ok(TextureProcessor::with_device(device, choice)),
        None if choice == TextureBackendChoice::Gpu => Err(error(
            regia_asset_pipeline::texture_gpu::codes::NO_ADAPTER,
            "this editor has no GPU device",
        )),
        None => Ok(TextureProcessor::cpu()),
    }
}

fn pack(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let request: PackRequest = request(params)?;
    let root = req_path::project_root(world);
    let recipe = req_path::project_file_in(&root, "path", &request.path)?;
    let out = output(&root, &request.out, request.overwrite)?;
    let plan = plan_pack(&recipe).map_err(|e| error(e.code, e.message))?;
    check_size(&request.path, plan.width, plan.height)?;
    for source in &plan.sources {
        check_size(&source.name, source.width, source.height)?;
    }
    let processor = processor(world, request.backend)?;
    let done = export_texpack(&recipe, &out, &processor).map_err(|e| error(e.code, e.message))?;
    Ok(json!({
        "path": request.path,
        "out": request.out,
        "width": done.width,
        "height": done.height,
        "backend": done.backend,
        "fallback": processor.fallback(),
    }))
}

fn effects(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let request: EffectsRequest = request(params)?;
    if request.outputs.is_empty() || request.outputs.len() > MAX_OUTPUTS {
        return Err(error(
            "texture_params",
            format!("outputs must hold 1 to {MAX_OUTPUTS} entries"),
        ));
    }
    let root = req_path::project_root(world);
    let source = req_path::project_file_in(&root, "path", &request.path)?;
    let mut outputs = Vec::with_capacity(request.outputs.len());
    for entry in &request.outputs {
        outputs.push(EffectOutput {
            out: output(&root, &entry.out, request.overwrite)?,
            effects: entry.effects.clone(),
            encoding: entry.encoding.unwrap_or(request.encoding),
        });
    }
    // A header that does not read is the decoder's error to report.
    if let Ok((width, height)) = image::image_dimensions(&source) {
        check_size(&request.path, width, height)?;
    }
    let processor = processor(world, request.backend)?;
    let done = export_effects(&source, request.encoding, &outputs, &processor)
        .map_err(|e| error(e.code, e.message))?;
    let files: Vec<Value> = request
        .outputs
        .iter()
        .zip(&done.files)
        .map(|(entry, file)| json!({"out": entry.out, "backend": file.backend}))
        .collect();
    Ok(json!({
        "path": request.path,
        "width": done.width,
        "height": done.height,
        "files": files,
        "transfers": done.transfers,
        "fallback": processor.fallback(),
    }))
}
