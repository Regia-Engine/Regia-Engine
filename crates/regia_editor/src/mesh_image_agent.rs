// SPDX-License-Identifier: MPL-2.0
//! `editor.ply_inspect`, `editor.stl_inspect` and `editor.psd_inspect`: the PLY and STL mesh
//! importers and the PSD image importer on the agent protocol (`book/agents/mesh-image-import.md`,
//! ADR-3244). `editor.splat_inspect`: the Gaussian-splat importers (`book/agents/gaussian-splats.md`,
//! ADR-16762).
//!
//! Each reads a file (by `path`) or its built-in fixture (`sample: "fixture"`) with the importer's
//! settings and returns what a cook would produce. Read-only: nothing is written and nothing in the
//! world changes.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::ply_import::{
    PlyEncoding, PlyImportSettings, convert_ply_to_glb, cube_fixture, read_ply_file,
};
use regia_asset_pipeline::psd_import::{PsdImportSettings, decode_psd, fixture, read_psd_file};
use regia_asset_pipeline::splat_import::{self, import_splat_bytes, import_splat_file};
use regia_asset_pipeline::stl_import::{
    StlImportSettings, convert_stl_to_glb, cube_fixture_binary, read_stl_file,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::{Handler, str_param};

/// An `invalid_params` error carrying `data.<key> = code`.
fn coded(key: &str, message: impl Into<String>, code: &str) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut() {
        data[key] = json!(code);
    }
    error
}

/// The `settings` RON text, if any.
fn settings_text<'a>(params: &'a Value, key: &str, bad: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get("settings") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(coded(
            key,
            "`settings` must be a RON string (the `.meta` settings text)",
            bad,
        )),
    }
}

/// Exactly one of `path` and `sample: "fixture"`; a `path` goes through the editor's one
/// document-path rule (ADR-7388): only files in the project or the
/// temp dir, `path_outside_project` otherwise.
fn source(
    world: &World,
    params: &Value,
    key: &str,
    bad: &str,
) -> Result<Option<std::path::PathBuf>, RpcError> {
    match (str_param(params, "path"), str_param(params, "sample")) {
        (Some(path), None) => crate::agent_ext::document_request_path(world, "path", path).map(Some),
        (None, Some("fixture")) => Ok(None),
        _ => Err(coded(
            key,
            "give exactly one of `path` (the file) or `sample: \"fixture\"`",
            bad,
        )),
    }
}

fn ply_inspect_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let err = |e: regia_asset_pipeline::ply_import::PlyError| coded("ply_error", e.to_string(), e.code());
    let settings =
        PlyImportSettings::try_from_meta_string(settings_text(params, "ply_error", "ply_bad_params")?)
            .map_err(err)?;
    let bytes = match source(world, params, "ply_error", "ply_bad_params")? {
        Some(path) => read_ply_file(&path, &settings.limits).map_err(err)?,
        None => cube_fixture(PlyEncoding::BinaryLittleEndian),
    };
    let conversion = convert_ply_to_glb(&bytes, &settings).map_err(err)?;
    Ok(json!(conversion.report))
}

fn stl_inspect_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let err = |e: regia_asset_pipeline::stl_import::StlError| coded("stl_error", e.to_string(), e.code());
    let settings =
        StlImportSettings::try_from_meta_string(settings_text(params, "stl_error", "stl_bad_params")?)
            .map_err(err)?;
    let bytes = match source(world, params, "stl_error", "stl_bad_params")? {
        Some(path) => read_stl_file(&path, &settings.limits).map_err(err)?,
        None => cube_fixture_binary(10.0),
    };
    let conversion = convert_stl_to_glb(&bytes, &settings).map_err(err)?;
    Ok(json!(conversion.report))
}

fn psd_inspect_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let err = |e: regia_asset_pipeline::psd_import::PsdError| coded("psd_error", e.to_string(), e.code());
    let settings =
        PsdImportSettings::try_from_meta_string(settings_text(params, "psd_error", "psd_bad_params")?)
            .map_err(err)?;
    let bytes = match source(world, params, "psd_error", "psd_bad_params")? {
        Some(path) => read_psd_file(&path, &settings.limits).map_err(err)?,
        None => fixture::small(),
    };
    let image = decode_psd(&bytes, &settings).map_err(err)?;
    Ok(json!({
        "width": image.width,
        "height": image.height,
        "bits_per_channel": image.depth,
        "grayscale": image.grayscale,
        "has_alpha": image.has_alpha,
        "layers": image.layers,
        "source": image.source,
    }))
}

fn splat_inspect_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let settings = settings_text(params, "splat_error", "splat_bad_params")?;
    let imported = match source(world, params, "splat_error", "splat_bad_params")? {
        Some(path) => import_splat_file(&path, settings),
        None => {
            let splats = splat_import::fixture::splats(1);
            let file = splat_import::fixture::gltf(&splats, 1).glb();
            import_splat_bytes(&file, "glb", None, settings)
        }
    };
    // The glTF container's own errors have no code: the file is not a glTF this importer can read.
    let splat_import::SplatImport { asset, info } = imported.map_err(|e| {
        coded(
            "splat_error",
            e.to_string(),
            e.code().unwrap_or("splat_gltf_invalid"),
        )
    })?;
    Ok(json!({
        "format": info.format.name(),
        "count": asset.splats().len(),
        "degree": asset.degree(),
        "version": info.version,
        "color_space": info.color_space,
        "antialiased": info.antialiased,
        "warnings": info.warnings,
    }))
}

fn params() -> &'static [ParamSchema] {
    &[
        ParamSchema {
            name: "path",
            kind: "string",
            required: false,
            description: "The file to read.",
        },
        ParamSchema {
            name: "sample",
            kind: "string",
            required: false,
            description: "\"fixture\": a built-in file (a smoke check).",
        },
        ParamSchema {
            name: "settings",
            kind: "string",
            required: false,
            description: "The `.meta` importer settings as RON, e.g. `(scale: 0.01)`.",
        },
    ]
}

/// The PLY, STL, PSD and Gaussian-splat importers' agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.ply_inspect",
                tool: "ply_inspect",
                description: "Run the PLY mesh importer (pure Rust, ADR-3244) on a .ply file with the given importer \
                settings and report what a cook would produce: encoding, vertices, triangles, whether normals, \
                colors and UVs are present, skipped faces. Read-only; writes nothing.",
                params: params(),
                result: "{ encoding, vertices, triangles, has_normals, has_colors, has_uvs, faces_skipped, truncated, warnings }",
                mutating: false,
                permission: Permission::Read,
            },
            ply_inspect_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.stl_inspect",
                tool: "stl_inspect",
                description: "Run the STL mesh importer (pure Rust, ADR-3244) on a .stl file with the given importer \
                settings and report what a cook would produce: encoding, triangles and vertices before and after \
                welding, dropped degenerate triangles, recomputed normals. Read-only; writes nothing.",
                params: params(),
                result: "{ encoding, triangles_in, triangles, vertices_in, vertices, welded_positions, \
                degenerate_removed, normals_recomputed, truncated, warnings }",
                mutating: false,
                permission: Permission::Read,
            },
            stl_inspect_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.psd_inspect",
                tool: "psd_inspect",
                description: "Run the PSD image importer (pure Rust, ADR-3244) on a .psd file with the given importer \
                settings (`layer`, `alpha`) and report the decoded image: size, bit depth, alpha, layer count and \
                what was decoded. Read-only; writes nothing.",
                params: params(),
                result: "{ width, height, bits_per_channel, grayscale, has_alpha, layers, source }",
                mutating: false,
                permission: Permission::Read,
            },
            psd_inspect_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.splat_inspect",
                tool: "editor_splat_inspect",
                description: "Run the Gaussian-splat importer (ADR-16762) on a .ply (3DGS), .gltf or .glb \
                (KHR_gaussian_splatting) or .spz file with the given importer settings and report what a cook would \
                produce: splat count, spherical-harmonic degree, SPZ version, glTF color space and the parts of the \
                file left out. Read-only; writes nothing.",
                params: params(),
                result: "{ format, count, degree, version, color_space, antialiased, warnings }",
                mutating: false,
                permission: Permission::Read,
            },
            splat_inspect_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError, key: &str) -> Option<String> {
        error
            .data
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    #[test]
    fn the_fixtures_report() {
        let mut world = World::new();
        let ply = ply_inspect_method(&mut world, &json!({ "sample": "fixture" })).expect("ply");
        assert_eq!(
            (ply["vertices"].as_u64(), ply["triangles"].as_u64()),
            (Some(8), Some(12))
        );
        let stl = stl_inspect_method(&mut world, &json!({ "sample": "fixture" })).expect("stl");
        assert_eq!(stl["vertices_in"], 36);
        assert_eq!(
            (ply["truncated"].as_bool(), stl["truncated"].as_bool()),
            (Some(false), Some(false))
        );
        let psd = psd_inspect_method(&mut world, &json!({ "sample": "fixture" })).expect("psd");
        assert_eq!(
            (psd["width"].as_u64(), psd["height"].as_u64()),
            (Some(3), Some(2))
        );
        let layer = psd_inspect_method(
            &mut world,
            &json!({ "sample": "fixture", "settings": "(layer: Some(\"Sprite\"))" }),
        )
        .expect("layer");
        assert_eq!(layer["source"], "Sprite");
        let splats = splat_inspect_method(&mut world, &json!({ "sample": "fixture" })).expect("splats");
        assert_eq!(
            splats,
            json!({
                "format": "gltf",
                "count": 7,
                "degree": 1,
                "version": null,
                "color_space": "srgb_rec709_display",
                "antialiased": false,
                "warnings": [],
            })
        );
    }

    #[test]
    fn errors_carry_documented_codes() {
        let mut world = World::new();
        let ply = ply_inspect_method(&mut world, &json!({})).expect_err("params");
        assert_eq!(code(&ply, "ply_error").as_deref(), Some("ply_bad_params"));
        let ply =
            ply_inspect_method(&mut world, &json!({ "path": "absent-regia-doc-path.ply" })).expect_err("io");
        assert_eq!(code(&ply, "ply_error").as_deref(), Some("ply_io"));
        let stl = stl_inspect_method(
            &mut world,
            &json!({ "sample": "fixture", "settings": "(unit: Parsecs)" }),
        )
        .expect_err("settings");
        assert_eq!(code(&stl, "stl_error").as_deref(), Some("stl_bad_settings"));
        let psd = psd_inspect_method(
            &mut world,
            &json!({ "sample": "fixture", "settings": "(layer: Some(\"Nope\"))" }),
        )
        .expect_err("layer");
        assert_eq!(code(&psd, "psd_error").as_deref(), Some("psd_layer_not_found"));
        let psd =
            psd_inspect_method(&mut world, &json!({ "sample": "fixture", "settings": 3 })).expect_err("type");
        assert_eq!(code(&psd, "psd_error").as_deref(), Some("psd_bad_params"));
        for (params, expected) in [
            (json!({}), "splat_bad_params"),
            (json!({ "path": "absent-regia-doc-path.spz" }), "splat_io"),
            (json!({ "sample": "fixture", "settings": 3 }), "splat_bad_params"),
        ] {
            let splat = splat_inspect_method(&mut world, &params).expect_err("refused");
            assert_eq!(code(&splat, "splat_error").as_deref(), Some(expected), "{params}");
        }
    }

    /// Each capture format reports its splats from a file, and a bad file reports its reason.
    #[test]
    fn splat_files_report_their_count_and_degree() {
        use splat_import::fixture::{gltf, ply, splats, spz_streams, spz_v4};
        let mut world = World::new();
        let dir = regia_test_utils::unique_temp_dir("splat-inspect");
        let known = splats(2);
        let spz = spz_v4(&spz_streams(&known, 2, 4), 7, 2, 1, &[]);
        for (name, bytes, version, antialiased) in [
            ("a.ply", ply(&known, 2), Value::Null, false),
            ("b.glb", gltf(&known, 2).glb(), Value::Null, false),
            ("c.spz", spz.clone(), json!(4), true),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).expect("write");
            let reply = splat_inspect_method(&mut world, &json!({ "path": path })).expect(name);
            assert_eq!(
                (
                    &reply["count"],
                    &reply["degree"],
                    &reply["version"],
                    &reply["antialiased"]
                ),
                (&json!(7), &json!(2), &version, &json!(antialiased)),
                "{name}: {reply}"
            );
        }
        let cut = dir.join("cut.spz");
        std::fs::write(&cut, &spz[..spz.len() - 9]).expect("write");
        let error = splat_inspect_method(&mut world, &json!({ "path": cut })).expect_err("truncated");
        assert_eq!(code(&error, "splat_error").as_deref(), Some("splat_spz_invalid"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_registered_methods_answer_by_name() {
        let mut world = World::new();
        let table = methods();
        for (name, field) in [
            ("editor.ply_inspect", "vertices"),
            ("editor.stl_inspect", "triangles"),
            ("editor.psd_inspect", "width"),
            ("editor.splat_inspect", "degree"),
        ] {
            let (_, handler) = table
                .iter()
                .find(|(schema, _)| schema.name == name)
                .unwrap_or_else(|| panic!("{name} is not registered"));
            let reply = handler(&mut world, &json!({ "sample": "fixture" }))
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert!(reply.get(field).is_some(), "{name}: {reply}");
        }
    }

    #[test]
    fn every_method_is_read_only() {
        for (schema, _) in methods() {
            assert!(!schema.mutating, "{}", schema.name);
        }
    }

    #[test]
    fn every_method_has_a_distinct_mcp_tool_name() {
        let mut seen = std::collections::BTreeSet::new();
        for (schema, _) in methods() {
            assert!(!schema.tool.is_empty(), "{} has no MCP tool name", schema.name);
            assert!(
                seen.insert(schema.tool),
                "{} reuses MCP tool `{}` within mesh_image_agent",
                schema.name,
                schema.tool
            );
            assert!(
                regia_agent::schema::method_by_tool(schema.tool).is_none(),
                "{} MCP tool `{}` collides with a built-in method",
                schema.name,
                schema.tool
            );
        }
    }

    #[test]
    fn editor_splat_inspect_dispatches_through_agent_protocol_for_glb_and_spz() {
        use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
        use regia_app::{App, MinimalPlugins};
        use splat_import::fixture::{gltf, splats, spz_streams, spz_v4};

        let root = regia_test_utils::unique_temp_dir("splat-inspect-protocol");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        let known = splats(2);
        let glb_path = root.join("assets/capture.glb");
        let spz_path = root.join("assets/capture.spz");
        std::fs::write(&glb_path, gltf(&known, 2).glb()).expect("write glb");
        std::fs::write(&spz_path, spz_v4(&spz_streams(&known, 2, 4), 7, 2, 1, &[])).expect("write spz");

        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.add_plugins(AgentPlugin);
        crate::agent_ext::install(app.world_mut());
        app.world_mut().insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        app.finish_plugins();
        app.update();

        let call = |app: &mut App, method: &str, params: Value| match call_local(
            app.world_mut(),
            method,
            params,
            Some("splat-inspect-protocol"),
        ) {
            LocalReply::Done(result) => result.unwrap_or_else(|e| panic!("{method}: {e:?}")),
            LocalReply::Pending(_) => panic!("{method} must be synchronous"),
        };

        let glb = call(
            &mut app,
            "editor.splat_inspect",
            json!({ "path": "assets/capture.glb" }),
        );
        assert_eq!(glb["format"], "gltf");
        assert_eq!(glb["count"], 7);
        assert_eq!(glb["degree"], 2);

        let spz = call(
            &mut app,
            "editor.splat_inspect",
            json!({ "path": "assets/capture.spz" }),
        );
        assert_eq!(spz["format"], "spz");
        assert_eq!(spz["count"], 7);
        assert_eq!(spz["degree"], 2);
        assert_eq!(spz["version"], 4);
        assert_eq!(spz["antialiased"], true);

        let runtime = call(&mut app, "splat.inspect", json!({}));
        assert_eq!(runtime["count"], 0);

        let _ = std::fs::remove_dir_all(&root);
    }
}
