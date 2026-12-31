// SPDX-License-Identifier: MPL-2.0
//! USD on the agent protocol (`book/agents/fbx-import.md` § USD, `book/agents/usd-export.md`,
//! ADR-3235, ADR-15569).
//!
//! `editor.usd_inspect` converts a `.usda`, `.usdc`, `.usd` or `.usdz` file (by `path`) or inline
//! `.usda` text (`text`) with [`regia_asset_pipeline::usd_import::convert_usd_to_glb`] and returns
//! the cook report. `editor.usd_export` writes a binary crate from a scene description.
//! `editor.usd_import_report` reads meshes, skeleton joint names, a clip duration, materials,
//! unmapped MaterialX ids and the node-sample count. Inspect and the import report are read-only.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::usd_import::{
    UsdExchange, UsdImportSettings, UsdJoint, UsdMaterialXShader, UsdMesh, UsdPreviewMaterial, UsdSkelSample,
    UsdSkeletonPrim, UsdSkin, UsdSource, UsdTranslateSample, UsdXform, convert_usd_to_glb, export_usdc,
    import_usd_exchange,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::{Handler, str_param};

/// Largest inline `text` an agent call may send (bytes).
const MAX_TEXT_BYTES: usize = 16 << 20;

/// An `invalid_params` error carrying `data.usd_error = code`.
fn usd_error(message: impl Into<String>, code: &str) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut() {
        data["usd_error"] = json!(code);
    }
    error
}

fn settings_from_params(params: &Value) -> Result<UsdImportSettings, RpcError> {
    let mut settings = UsdImportSettings::default();
    if let Some(scale) = params.get("scale") {
        settings.scale = scale
            .as_f64()
            .filter(|s| s.is_finite() && *s > 0.0)
            .ok_or_else(|| usd_error("`scale` must be a positive number", "usd_bad_params"))?
            as f32;
    }
    if let Some(unit) = params.get("meters_per_unit") {
        settings.meters_per_unit = Some(
            unit.as_f64()
                .filter(|s| s.is_finite() && *s > 0.0)
                .ok_or_else(|| usd_error("`meters_per_unit` must be a positive number", "usd_bad_params"))?,
        );
    }
    if let Some(axis) = params.get("up_axis") {
        match axis.as_str() {
            Some(axis @ ("Y" | "Z")) => settings.up_axis = Some(axis.to_string()),
            _ => return Err(usd_error("`up_axis` must be \"Y\" or \"Z\"", "usd_bad_params")),
        }
    }
    Ok(settings)
}

/// `editor.usd_inspect`.
fn usd_inspect_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let settings = settings_from_params(params)?;
    let conversion = match (str_param(params, "path"), str_param(params, "text")) {
        (Some(path), None) => {
            // ADR-7388: only files in the project or the temp dir.
            let path = crate::agent_ext::document_request_path(world, "path", path)?;
            convert_usd_to_glb(UsdSource::File(&path), &settings)
        }
        (None, Some(text)) => {
            if text.len() > MAX_TEXT_BYTES {
                return Err(usd_error(
                    format!("inline `text` is limited to {MAX_TEXT_BYTES} bytes"),
                    "usd_bad_params",
                ));
            }
            convert_usd_to_glb(
                UsdSource::Bytes {
                    name: "inline.usda",
                    bytes: text.as_bytes(),
                },
                &settings,
            )
        }
        _ => {
            return Err(usd_error(
                "give exactly one of `path` (a .usda/.usdc/.usd/.usdz file) or `text` (inline .usda)",
                "usd_bad_params",
            ));
        }
    }
    .map_err(|e| usd_error(e.to_string(), e.code()))?;
    let mut out = serde_json::to_value(&conversion.report)
        .map_err(|e| RpcError::internal(format!("report serialization: {e}")))?;
    out["glb_bytes"] = json!(conversion.glb.len());
    Ok(out)
}

fn bad(message: impl Into<String>) -> RpcError {
    usd_error(message, "usd_bad_params")
}

fn finite_f32(value: &Value, what: &str) -> Result<f32, RpcError> {
    value
        .as_f64()
        .filter(|n| n.is_finite())
        .map(|n| n as f32)
        .ok_or_else(|| bad(format!("{what} must be a finite number")))
}

fn vec3_param(value: &Value, what: &str) -> Result<[f32; 3], RpcError> {
    let row = value
        .as_array()
        .filter(|row| row.len() == 3)
        .ok_or_else(|| bad(format!("{what} must be three numbers")))?;
    Ok([
        finite_f32(&row[0], what)?,
        finite_f32(&row[1], what)?,
        finite_f32(&row[2], what)?,
    ])
}

fn i32s(value: &Value, what: &str) -> Result<Vec<i32>, RpcError> {
    let row = value
        .as_array()
        .ok_or_else(|| bad(format!("{what} must be an array of integers")))?;
    let mut out = Vec::with_capacity(row.len());
    for item in row {
        let n = item
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| bad(format!("{what} must be an array of integers")))?;
        out.push(n);
    }
    Ok(out)
}

fn f32s(value: &Value, what: &str) -> Result<Vec<f32>, RpcError> {
    let row = value
        .as_array()
        .ok_or_else(|| bad(format!("{what} must be an array of numbers")))?;
    let mut out = Vec::with_capacity(row.len());
    for item in row {
        out.push(finite_f32(item, what)?);
    }
    Ok(out)
}

fn name_of(value: &Value, what: &str) -> Result<String, RpcError> {
    value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .ok_or_else(|| bad(format!("{what} needs a non-empty `name`")))
}

fn opt_f32(value: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(n) => Ok(Some(finite_f32(n, key)?)),
    }
}

fn scene_from_params(params: &Value) -> Result<UsdExchange, RpcError> {
    let mut scene = UsdExchange::default();
    if let Some(meshes) = params.get("meshes") {
        let meshes = meshes
            .as_array()
            .ok_or_else(|| bad("`meshes` must be an array"))?;
        for mesh in meshes {
            let points = mesh
                .get("points")
                .and_then(Value::as_array)
                .ok_or_else(|| bad("`points` must be an array of positions"))?;
            let mut positions = Vec::with_capacity(points.len());
            for point in points {
                positions.push(vec3_param(point, "`points`")?);
            }
            scene.meshes.push(UsdMesh {
                name: name_of(mesh, "a mesh")?,
                points: positions,
                face_vertex_counts: i32s(mesh.get("counts").unwrap_or(&Value::Null), "`counts`")?,
                face_vertex_indices: i32s(mesh.get("indices").unwrap_or(&Value::Null), "`indices`")?,
                material: match mesh.get("material") {
                    None | Some(Value::Null) => None,
                    Some(name) => Some(
                        name.as_str()
                            .filter(|name| !name.is_empty())
                            .ok_or_else(|| bad("`material` must be a name"))?
                            .to_string(),
                    ),
                },
            });
        }
    }
    if let Some(materials) = params.get("materials") {
        let materials = materials
            .as_array()
            .ok_or_else(|| bad("`materials` must be an array"))?;
        for material in materials {
            scene.materials.push(UsdPreviewMaterial {
                name: name_of(material, "a material")?,
                diffuse_color: vec3_param(material.get("diffuse").unwrap_or(&Value::Null), "`diffuse`")?,
                metallic: finite_f32(material.get("metallic").unwrap_or(&Value::Null), "`metallic`")?,
                roughness: finite_f32(material.get("roughness").unwrap_or(&Value::Null), "`roughness`")?,
                opacity: finite_f32(material.get("opacity").unwrap_or(&Value::Null), "`opacity`")?,
            });
        }
    }
    if let Some(xforms) = params.get("xforms") {
        let xforms = xforms
            .as_array()
            .ok_or_else(|| bad("`xforms` must be an array"))?;
        for xform in xforms {
            let mut samples = Vec::new();
            if let Some(rows) = xform.get("samples") {
                let rows = rows.as_array().ok_or_else(|| bad("`samples` must be an array"))?;
                for row in rows {
                    samples.push(UsdTranslateSample {
                        time: finite_f32(row.get("time").unwrap_or(&Value::Null), "`time`")?,
                        translation: vec3_param(
                            row.get("translation").unwrap_or(&Value::Null),
                            "`translation`",
                        )?,
                    });
                }
            }
            scene.xforms.push(UsdXform {
                name: name_of(xform, "an xform")?,
                parent: None,
                translation: vec3_param(xform.get("translation").unwrap_or(&Value::Null), "`translation`")?,
                samples,
            });
        }
    }
    if let Some(skeleton) = params.get("skeleton").filter(|v| !v.is_null()) {
        let mut joints = Vec::new();
        let rows = skeleton
            .get("joints")
            .and_then(Value::as_array)
            .ok_or_else(|| bad("`skeleton.joints` must be an array"))?;
        for joint in rows {
            joints.push(UsdJoint {
                name: name_of(joint, "a joint")?,
                rest_translation: vec3_param(joint.get("rest").unwrap_or(&Value::Null), "`rest`")?,
            });
        }
        let mut samples = Vec::new();
        if let Some(rows) = skeleton.get("samples") {
            let rows = rows
                .as_array()
                .ok_or_else(|| bad("`skeleton.samples` must be an array"))?;
            for row in rows {
                let translations = row
                    .get("translations")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad("`translations` must be an array of positions"))?;
                let mut vectors = Vec::with_capacity(translations.len());
                for vector in translations {
                    vectors.push(vec3_param(vector, "`translations`")?);
                }
                samples.push(UsdSkelSample {
                    time: finite_f32(row.get("time").unwrap_or(&Value::Null), "`time`")?,
                    translations: vectors,
                });
            }
        }
        scene.skeletons.push(UsdSkeletonPrim {
            name: name_of(skeleton, "a skeleton")?,
            joints,
            samples,
        });
    }
    if let Some(skin) = params.get("skin").filter(|v| !v.is_null()) {
        let mesh = skin
            .get("mesh")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| bad("`skin.mesh` must name a mesh"))?;
        scene.skins.push(UsdSkin {
            mesh: mesh.to_string(),
            element_size: match skin.get("element_size") {
                None | Some(Value::Null) => 1,
                Some(n) => n
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad("`element_size` must be a positive integer"))?,
            },
            joint_indices: i32s(
                skin.get("joint_indices").unwrap_or(&Value::Null),
                "`joint_indices`",
            )?,
            joint_weights: f32s(
                skin.get("joint_weights").unwrap_or(&Value::Null),
                "`joint_weights`",
            )?,
        });
    }
    if let Some(shaders) = params.get("materialx") {
        let shaders = shaders
            .as_array()
            .ok_or_else(|| bad("`materialx` must be an array"))?;
        for shader in shaders {
            let info_id = shader
                .get("type")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| bad("a MaterialX shader needs `type`"))?;
            scene.materialx.push(UsdMaterialXShader {
                name: name_of(shader, "a MaterialX shader")?,
                info_id: info_id.to_string(),
                base_color: match shader.get("base_color") {
                    None | Some(Value::Null) => None,
                    Some(color) => Some(vec3_param(color, "`base_color`")?),
                },
                metalness: opt_f32(shader, "metalness")?,
                roughness: opt_f32(shader, "roughness")?,
                opacity: opt_f32(shader, "opacity")?,
            });
        }
    }
    Ok(scene)
}

/// `editor.usd_export`. The path is confined before the scene is read, so a path outside the
/// project is `path_outside_project` even when the scene fields are absent.
fn usd_export_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = str_param(params, "path").ok_or_else(|| bad("`path` must name a .usdc file"))?;
    let path = crate::agent_ext::document_request_path(world, "path", path)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name.ends_with(".usdc") {
        return Err(bad("`path` must end with .usdc"));
    }
    let scene = scene_from_params(params)?;
    let bytes = export_usdc(&scene).map_err(|e| usd_error(e.to_string(), e.code()))?;
    crate::atomic_write::write_atomic(&path, &bytes).map_err(|error| usd_error(error, "usd_io"))?;
    Ok(json!({ "bytes": bytes.len(), "path": path.to_string_lossy() }))
}

fn report_json(report: regia_asset_pipeline::usd_import::UsdExchangeReport) -> Value {
    let meshes: Vec<Value> = report
        .scene
        .meshes
        .iter()
        .map(|mesh| {
            json!({
                "name": mesh.name,
                "points": mesh.points.len(),
                "faces": mesh.face_vertex_counts.len(),
            })
        })
        .collect();
    let materials: Vec<Value> = report
        .scene
        .materials
        .iter()
        .map(|material| {
            json!({
                "name": material.name,
                "diffuse": material.diffuse_color,
                "metallic": material.metallic,
                "roughness": material.roughness,
                "opacity": material.opacity,
            })
        })
        .collect();
    let node_sample_count: usize = report.scene.xforms.iter().map(|xform| xform.samples.len()).sum();
    json!({
        "meshes": meshes,
        "skeleton_joints": report.skeleton.as_ref().map(|skeleton| skeleton.joint_names.clone()).unwrap_or_default(),
        "clip_duration": report.clip.as_ref().map(|clip| clip.duration),
        "materials": materials,
        "unmapped_mtlx": report.unmapped_mtlx,
        "node_sample_count": node_sample_count,
    })
}

/// `editor.usd_import_report`.
fn usd_import_report_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let settings = settings_from_params(params)?;
    let report = match (str_param(params, "path"), str_param(params, "text")) {
        (Some(path), None) => {
            let path = crate::agent_ext::document_request_path(world, "path", path)?;
            import_usd_exchange(UsdSource::File(&path), &settings)
        }
        (None, Some(text)) => {
            if text.len() > MAX_TEXT_BYTES {
                return Err(bad(format!("inline `text` is limited to {MAX_TEXT_BYTES} bytes")));
            }
            import_usd_exchange(
                UsdSource::Bytes {
                    name: "inline.usda",
                    bytes: text.as_bytes(),
                },
                &settings,
            )
        }
        _ => return Err(bad("give exactly one of `path` or `text`")),
    }
    .map_err(|e| usd_error(e.to_string(), e.code()))?;
    Ok(report_json(report))
}

/// The USD importer's agent surface. Inspect stays first.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.usd_inspect",
                tool: "usd_inspect",
                description: "Run the USD importer (pure-Rust reader, ADR-3235) on a .usda, .usdc, .usd or .usdz file \
            or inline .usda text and report what a cook would produce: layers read, unit and up axis, prims, \
            nodes, meshes, instanced meshes, vertices, triangles, materials, textures, cameras, lights, variant \
            selections, warnings. Read-only; writes nothing.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "The USD file (sublayers, references, payloads and textures are read inside its \
                    project, or its folder outside a project).",
                    },
                    ParamSchema {
                        name: "text",
                        kind: "string",
                        required: false,
                        description: "Inline .usda text instead of a file (at most 16 MiB; external files are reported \
                    missing).",
                    },
                    ParamSchema {
                        name: "scale",
                        kind: "number",
                        required: false,
                        description: "Uniform scale after the unit conversion to meters (default 1).",
                    },
                    ParamSchema {
                        name: "meters_per_unit",
                        kind: "number",
                        required: false,
                        description: "Override the stage's metersPerUnit (USD's fallback is 0.01).",
                    },
                    ParamSchema {
                        name: "up_axis",
                        kind: "string",
                        required: false,
                        description: "Override the stage's upAxis: \"Y\" or \"Z\".",
                    },
                ],
                result: "{ format, layers, meters_per_unit, up_axis, scale, prims, nodes, meshes, instanced_meshes, \
            vertices, triangles, materials, textures, cameras, lights, variant_selections, warnings, glb_bytes }",
                mutating: false,
                permission: Permission::Read,
            },
            usd_inspect_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.usd_export",
                tool: "usd_export",
                description: "Write a binary USD crate (.usdc) from meshes, translate samples, a UsdPreviewSurface, \
            a translation-only skeleton, skin weights and MaterialX standard_surface shaders (ADR-15569). \
            The path is confined before the scene is read.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "Destination file. The name must end with .usdc. Confined to the project or the temp dir.",
                    },
                    ParamSchema {
                        name: "meshes",
                        kind: "array",
                        required: false,
                        description: "Meshes: { name, points:[[x,y,z]], counts, indices, material? }.",
                    },
                    ParamSchema {
                        name: "materials",
                        kind: "array",
                        required: false,
                        description: "UsdPreviewSurface values: { name, diffuse:[r,g,b], metallic, roughness, opacity }.",
                    },
                    ParamSchema {
                        name: "xforms",
                        kind: "array",
                        required: false,
                        description: "Translate ops: { name, translation:[x,y,z], samples:[{ time, translation }] }.",
                    },
                    ParamSchema {
                        name: "skeleton",
                        kind: "object",
                        required: false,
                        description: "{ name, joints:[{ name, rest:[x,y,z] }], samples:[{ time, translations }] }. \
                    Joint names use / between a joint and its parent, parents first.",
                    },
                    ParamSchema {
                        name: "skin",
                        kind: "object",
                        required: false,
                        description: "{ mesh, joint_indices, joint_weights, element_size }.",
                    },
                    ParamSchema {
                        name: "materialx",
                        kind: "array",
                        required: false,
                        description: "Shaders: { name, type, base_color?, metalness?, roughness?, opacity? }. \
                    type is the info:id token.",
                    },
                ],
                result: "{ bytes, path }",
                mutating: true,
                permission: Permission::Assets,
            },
            usd_export_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.usd_import_report",
                tool: "usd_import_report",
                description: "Read a USD file or inline .usda text and report meshes, skeleton joint names, the clip \
            duration, preview materials, unmapped MaterialX ids and the number of transform samples. Read-only.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "A .usda, .usdc, .usd or .usdz file in the project or the temp dir.",
                    },
                    ParamSchema {
                        name: "text",
                        kind: "string",
                        required: false,
                        description: "Inline .usda text instead of a file (at most 16 MiB).",
                    },
                    ParamSchema {
                        name: "scale",
                        kind: "number",
                        required: false,
                        description: "Uniform scale after the unit conversion to meters (default 1).",
                    },
                    ParamSchema {
                        name: "meters_per_unit",
                        kind: "number",
                        required: false,
                        description: "Override the stage's metersPerUnit.",
                    },
                    ParamSchema {
                        name: "up_axis",
                        kind: "string",
                        required: false,
                        description: "Override the stage's upAxis: \"Y\" or \"Z\".",
                    },
                ],
                result: "{ meshes:[{ name, points, faces }], skeleton_joints, clip_duration, \
            materials:[{ name, diffuse, metallic, roughness, opacity }], unmapped_mtlx, node_sample_count }",
                mutating: false,
                permission: Permission::Read,
            },
            usd_import_report_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRI: &str = "#usda 1.0\n(\n    metersPerUnit = 1\n    upAxis = \"Z\"\n)\ndef Mesh \"Tri\"\n{\n    \
                       int[] faceVertexCounts = [3]\n    int[] faceVertexIndices = [0, 1, 2]\n    \
                       point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]\n}\n";

    fn code(error: &RpcError) -> Option<String> {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("usd_error"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    #[test]
    fn the_agent_method_reports_inline_text_and_files() {
        let mut world = World::new();
        let inline = usd_inspect_method(&mut world, &json!({ "text": TRI })).expect("inline");
        assert_eq!(inline["format"], "usda");
        assert_eq!(inline["meshes"], 1);
        assert_eq!(inline["triangles"], 1);
        assert_eq!(inline["up_axis"], "Z");
        assert!(inline["glb_bytes"].as_u64().is_some_and(|n| n > 0));
        let overridden = usd_inspect_method(
            &mut world,
            &json!({ "text": TRI, "up_axis": "Y", "meters_per_unit": 0.01 }),
        )
        .expect("override");
        assert_eq!(overridden["up_axis"], "Y");
        assert_eq!(overridden["meters_per_unit"], 0.01);

        let dir = regia_test_utils::unique_temp_dir("usd-agent");
        let path = dir.join("tri.usda");
        std::fs::write(&path, TRI).expect("write");
        let file = usd_inspect_method(&mut world, &json!({ "path": path.to_string_lossy() })).expect("path");
        assert_eq!(file["layers"], json!(["tri.usda"]));
        let again =
            usd_inspect_method(&mut world, &json!({ "path": path.to_string_lossy() })).expect("again");
        assert_eq!(file, again, "same call, same answer");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_agent_method_reports_typed_error_codes() {
        let mut world = World::new();
        let cases = [
            (json!({}), "usd_bad_params"),
            (json!({ "text": TRI, "path": "x.usda" }), "usd_bad_params"),
            (json!({ "text": TRI, "scale": 0 }), "usd_bad_params"),
            (json!({ "text": TRI, "up_axis": "X" }), "usd_bad_params"),
            (json!({ "text": TRI, "meters_per_unit": -1 }), "usd_bad_params"),
            (json!({ "path": "absent-regia-doc-path.usda" }), "usd_io"),
            (json!({ "text": "plain words" }), "usd_not_usd"),
            (json!({ "text": "#usda 1.0\ndef Xform \"A\" {" }), "usd_parse"),
            (
                json!({ "text": "#usda 1.0\ndef Xform \"A\" {}\n" }),
                "usd_no_mesh",
            ),
        ];
        for (params, expected) in cases {
            let error = usd_inspect_method(&mut world, &params).expect_err("must fail");
            assert_eq!(code(&error).as_deref(), Some(expected), "{params}");
            assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS);
        }
    }

    #[test]
    fn the_schema_rows_keep_inspect_first() {
        let rows = methods();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0.name, "editor.usd_inspect");
        assert!(!rows[0].0.mutating);
        assert!(matches!(rows[0].0.permission, Permission::Read));
        assert_eq!(rows[1].0.name, "editor.usd_export");
        assert!(rows[1].0.mutating);
        assert!(matches!(rows[1].0.permission, Permission::Assets));
        assert_eq!(rows[2].0.name, "editor.usd_import_report");
        assert!(!rows[2].0.mutating);
        assert!(matches!(rows[2].0.permission, Permission::Read));
    }

    #[test]
    fn export_preserves_neighboring_files_and_respects_editor_locks() {
        let mut world = World::new();
        let dir = regia_test_utils::unique_temp_dir("usd-agent-write");
        let path = dir.join("scene.usdc");
        let neighbor = dir.join("scene.usdc.partial");
        regia_test_utils::write_atomic(&neighbor, b"unrelated").expect("neighbor");
        let params = json!({ "path": path.to_string_lossy() });
        usd_export_method(&mut world, &params).expect("export");
        assert_eq!(std::fs::read(&neighbor).expect("neighbor"), b"unrelated");
        let original = std::fs::read(&path).expect("crate");
        crate::atomic_write::set_locked_by_others(
            &dir,
            [("scene.usdc".to_owned(), "another user".to_owned())].into(),
        );
        let result = usd_export_method(&mut world, &params);
        crate::atomic_write::set_locked_by_others(&dir, Default::default());
        assert_eq!(code(&result.expect_err("locked")).as_deref(), Some("usd_io"));
        assert_eq!(std::fs::read(&path).expect("unchanged"), original);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_then_import_report_round_trips_mesh_skel_and_samples() {
        let mut world = World::new();
        let dir = regia_test_utils::unique_temp_dir("usd-agent-export");
        let path = dir.join("scene.usdc");
        let written = usd_export_method(
            &mut world,
            &json!({
                "path": path.to_string_lossy(),
                "meshes": [{
                    "name": "Body",
                    "points": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                    "counts": [3],
                    "indices": [0, 1, 2],
                    "material": "Paint"
                }],
                "materials": [{
                    "name": "Paint",
                    "diffuse": [0.2, 0.4, 0.8],
                    "metallic": 0.25,
                    "roughness": 0.5,
                    "opacity": 1.0
                }],
                "xforms": [{
                    "name": "World",
                    "translation": [0.0, 0.0, 0.0],
                    "samples": [
                        {"time": 0.0, "translation": [0.0, 0.0, 0.0]},
                        {"time": 1.0, "translation": [2.0, 0.0, 0.0]}
                    ]
                }],
                "skeleton": {
                    "name": "Skel",
                    "joints": [
                        {"name": "root", "rest": [0.0, 0.0, 0.0]},
                        {"name": "root/tip", "rest": [0.0, 1.0, 0.0]}
                    ],
                    "samples": [
                        {"time": 0.0, "translations": [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0]]},
                        {"time": 1.0, "translations": [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]}
                    ]
                },
                "skin": {
                    "mesh": "Body",
                    "joint_indices": [0, 0, 1],
                    "joint_weights": [1.0, 1.0, 1.0],
                    "element_size": 1
                }
            }),
        )
        .expect("export");
        assert!(written["bytes"].as_u64().is_some_and(|n| n > 0));
        let report =
            usd_import_report_method(&mut world, &json!({ "path": path.to_string_lossy() })).expect("report");
        assert_eq!(report["meshes"][0]["name"], "Body");
        assert_eq!(report["meshes"][0]["points"], 3);
        assert_eq!(report["skeleton_joints"], json!(["root", "root/tip"]));
        assert_eq!(report["clip_duration"], 1.0);
        assert_eq!(report["materials"][0]["name"], "Paint");
        assert_eq!(report["node_sample_count"], 2);
        let refused = usd_export_method(
            &mut world,
            &json!({ "path": dir.join("scene.usda").to_string_lossy() }),
        )
        .expect_err("suffix");
        assert_eq!(code(&refused).as_deref(), Some("usd_bad_params"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_import_report_names_unmapped_materialx() {
        let mut world = World::new();
        let text = "#usda 1.0\n(\n    metersPerUnit = 1\n    upAxis = \"Y\"\n)\n\
                    def Xform \"World\"\n{\n    def Scope \"Looks\"\n    {\n        \
                    def Shader \"Noise\"\n        {\n            uniform token info:id = \"ND_noise3d_float\"\n        \
                    }\n    }\n}\n";
        let report = usd_import_report_method(&mut world, &json!({ "text": text })).expect("report");
        assert_eq!(report["unmapped_mtlx"], json!(["ND_noise3d_float"]));
        assert_eq!(report["node_sample_count"], 0);
        let both = usd_import_report_method(&mut world, &json!({ "text": text, "path": "x.usda" }))
            .expect_err("xor");
        assert_eq!(code(&both).as_deref(), Some("usd_bad_params"));
    }
}
