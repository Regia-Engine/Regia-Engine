// SPDX-License-Identifier: MPL-2.0
//! The starter content pack over the protocol (`docs/specs/61` § 7, `book/agents/templates.md`):
//! `starter.verify` checks a pack's provenance, licenses, hashes and budgets, and
//! `content.starter_list` lists its assets with their class, size, license, generator and whether
//! the open project holds an unchanged copy, and `content.starter_credits` returns the credit line
//! (file, license, credit) of every pack and template file and checks the credits book page.
//! Editor methods: packs are read from the engine folder, which a game build does not ship.

use std::path::{Path, PathBuf};

use regia_agent::extension::AgentHandler;
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_templates::starter::{self, CORE_PACK_ID, StarterError, StarterPack};
use serde_json::{Map, Value, json};

use crate::agent_ext::EditorProject;

const HINT: &str = "see book/agents/templates.md";

/// The folder under a project's `assets/` that starter content installs into.
pub const INSTALL_DIR: &str = "assets/starter";

const PACK_PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "pack",
    kind: "string",
    required: false,
    description: "Pack id under <engine>/starter-content/ (default core).",
}];

/// `starter.verify`, `content.starter_list` and `content.starter_credits`.
#[must_use]
pub fn methods() -> [(MethodSchema, AgentHandler); 3] {
    [
        (
            MethodSchema {
                name: "starter.verify",
                tool: "starter_verify",
                description: "Checks a starter pack: every asset has a provenance record with an allowed license and a matching BLAKE3 hash, licenses.ron and ATTRIBUTION.md agree with the records, and the source, cooked and per-class budgets hold. Errors: starter_pack_missing, starter_pack_corrupt, starter_params.",
                params: PACK_PARAMS,
                result: "{ ok, pack, problems: [{ asset, code, detail }], assets, cooked_mb, source_mb, cooked_mb_by_class }",
                mutating: false,
                permission: Permission::Read,
            },
            verify,
        ),
        (
            MethodSchema {
                name: "content.starter_list",
                tool: "content_starter_list",
                description: "Lists a starter pack's assets by class with size, license, generator and the open project's installed state (missing, installed or modified under assets/starter/). Errors: starter_pack_missing, starter_pack_corrupt, starter_params.",
                params: PACK_PARAMS,
                result: "{ pack, version, classes: { class: count }, assets: [{ id, class, bytes, license, generator, installed }], project_open }",
                mutating: false,
                permission: Permission::Read,
            },
            list,
        ),
        (
            MethodSchema {
                name: "content.starter_credits",
                tool: "content_starter_credits",
                description: "Returns the credit line (file, license, credit) of every file in a starter pack and in the project templates, and checks them: a file with no credit line is starter_credit_missing, and when the checkout holds book/user-guide/starter-credits.md, a row that names another license or credit is starter_credit_mismatch and a row for a file that is gone is starter_credit_stale. Errors: starter_pack_missing, starter_pack_corrupt, starter_params.",
                params: PACK_PARAMS,
                result: "{ ok, pack, files, lines: [{ file, license, credit }], problems: [{ asset, code, detail }], page }",
                mutating: false,
                permission: Permission::Read,
            },
            credits,
        ),
    ]
}

fn error(reason: &str, message: impl Into<String>) -> RpcError {
    let mut rpc = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = rpc.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!(HINT));
    }
    rpc
}

fn pack_error(e: &StarterError) -> RpcError {
    error(e.code(), e.to_string())
}

fn pack_id(params: &Value) -> Result<String, RpcError> {
    let empty = Map::new();
    let fields = match params {
        Value::Null => &empty,
        Value::Object(fields) => fields,
        _ => return Err(error("starter_params", "expected an object")),
    };
    if let Some(key) = fields.keys().find(|key| key.as_str() != "pack") {
        return Err(error("starter_params", format!("unknown parameter `{key}`")));
    }
    match fields.get("pack") {
        None | Some(Value::Null) => Ok(CORE_PACK_ID.to_owned()),
        Some(Value::String(id))
            if !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') =>
        {
            Ok(id.clone())
        }
        Some(_) => Err(error("starter_params", "`pack` must be a lowercase pack id")),
    }
}

/// Opens the requested pack in the engine checkout the editor runs from (`REGIA_ENGINE_DIR`, the
/// checkout around the executable, or a debug build's own checkout).
fn open(params: &Value) -> Result<StarterPack, RpcError> {
    let id = pack_id(params)?;
    let root = engine_root()?;
    starter::open_pack(&root, &id).map_err(|e| pack_error(&e))
}

fn engine_root() -> Result<PathBuf, RpcError> {
    crate::scaffold::engine_checkout().ok_or_else(|| {
        error(
            "starter_pack_missing",
            "no engine checkout found: set REGIA_ENGINE_DIR to the engine folder that holds starter-content/",
        )
    })
}

fn verify_pack(pack: &StarterPack) -> Value {
    let report = starter::verify(pack);
    let problems: Vec<Value> = report
        .problems
        .iter()
        .map(|p| json!({ "asset": p.asset, "code": p.code, "detail": p.detail }))
        .collect();
    json!({
        "ok": report.ok,
        "pack": pack.manifest.id,
        "problems": problems,
        "assets": report.assets,
        "cooked_mb": report.cooked_mb,
        "source_mb": report.source_mb,
        "cooked_mb_by_class": report.cooked_mb_by_class,
    })
}

fn verify(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pack = open(params)?;
    Ok(verify_pack(&pack))
}

fn credits(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = pack_id(params)?;
    let root = engine_root()?;
    let check = starter::check_engine_credits(&root, &id).map_err(|e| pack_error(&e))?;
    let ok = check.ok();
    let problem =
        |p: &starter::VerifyProblem| json!({ "asset": p.asset, "code": p.code, "detail": p.detail });
    let problems: Vec<Value> = check
        .report
        .uncredited
        .iter()
        .chain(&check.page_problems)
        .map(problem)
        .collect();
    let lines: Vec<Value> = check
        .report
        .lines
        .iter()
        .map(|l| json!({ "file": l.file, "license": l.license, "credit": l.credit }))
        .collect();
    let page = check.page_present.then_some(starter::CREDITS_PAGE);
    Ok(json!({
        "ok": ok,
        "pack": id,
        "files": lines.len() + check.report.uncredited.len(),
        "lines": lines,
        "problems": problems,
        "page": page,
    }))
}

/// `missing`, `installed` (the project's copy has the pack's bytes) or `modified`.
fn installed_state(project: Option<&Path>, pack: &StarterPack, asset: &str) -> &'static str {
    if !starter::portable_asset_id(asset) {
        return "missing";
    }
    let Some(project) = project else {
        return "missing";
    };
    let Ok(copy) = std::fs::read(project.join(INSTALL_DIR).join(asset)) else {
        return "missing";
    };
    match std::fs::read(pack.root.join(asset)) {
        Ok(source) if source == copy => "installed",
        _ => "modified",
    }
}

fn list_pack(project: Option<&Path>, pack: &StarterPack) -> Value {
    let assets: Vec<Value> = starter::list_assets(pack)
        .into_iter()
        .map(|a| {
            let installed = installed_state(project, pack, &a.id);
            json!({
                "id": a.id,
                "class": a.class,
                "bytes": a.bytes,
                "license": a.license,
                "generator": a.generator,
                "installed": installed,
            })
        })
        .collect();
    let classes: Map<String, Value> = pack
        .manifest
        .classes
        .iter()
        .map(|(class, ids)| (class.clone(), json!(ids.len())))
        .collect();
    json!({
        "pack": pack.manifest.id,
        "version": pack.manifest.version,
        "classes": classes,
        "assets": assets,
        "project_open": project.is_some(),
    })
}

fn list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pack = open(params)?;
    let project: Option<PathBuf> = world.get_resource::<EditorProject>().and_then(|p| p.root.clone());
    Ok(list_pack(project.as_deref(), &pack))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        let (_, handler) = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == method)
            .unwrap_or_else(|| panic!("{method} registered"));
        handler(world, &params)
    }

    fn reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d["reason"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn verify_reports_the_core_pack_clean() {
        let mut world = World::new();
        let report = call(&mut world, "starter.verify", json!({})).expect("verify");
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["pack"], "core");
        assert_eq!(report["assets"], 102);
        assert_eq!(report["problems"], json!([]));
    }

    #[test]
    fn list_reports_classes_and_the_installed_state() {
        let root = regia_test_utils::unique_temp_dir("agent-starter-list");
        let mut world = World::new();
        world.insert_resource(EditorProject {
            root: Some(root.clone()),
        });
        let before = call(&mut world, "content.starter_list", json!({ "pack": "core" })).expect("list");
        assert_eq!(before["classes"]["materials"], 24);
        assert_eq!(before["project_open"], true);
        let cube = |v: &Value| {
            v["assets"]
                .as_array()
                .and_then(|a| a.iter().find(|x| x["id"] == "meshes/cube.glb").cloned())
                .expect("the cube is listed")
        };
        assert_eq!(cube(&before)["installed"], "missing");
        assert_eq!(cube(&before)["license"], "CC0-1.0");
        let pack = open(&json!({})).expect("open");
        let target = root.join(INSTALL_DIR).join("meshes/cube.glb");
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        std::fs::copy(pack.root.join("meshes/cube.glb"), &target).expect("install the cube");
        let after = call(&mut world, "content.starter_list", json!({})).expect("list");
        assert_eq!(cube(&after)["installed"], "installed");
        std::fs::write(&target, b"edited").expect("edit the copy");
        let edited = call(&mut world, "content.starter_list", json!({})).expect("list");
        assert_eq!(cube(&edited)["installed"], "modified");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn credits_list_every_pack_file_with_a_license() {
        let mut world = World::new();
        let credits =
            call(&mut world, "content.starter_credits", json!({ "pack": "core" })).expect("credits");
        assert_eq!(credits["ok"], true, "{}", credits["problems"]);
        assert_eq!(credits["pack"], "core");
        assert_eq!(credits["problems"], json!([]));
        assert_eq!(credits["page"], "book/user-guide/starter-credits.md");
        let lines = credits["lines"].as_array().expect("lines");
        assert_eq!(credits["files"], lines.len());
        let pack = open(&json!({})).expect("open");
        let assets: usize = pack.manifest.classes.values().map(Vec::len).sum();
        let pack_lines: Vec<&Value> = lines
            .iter()
            .filter(|l| {
                l["file"]
                    .as_str()
                    .is_some_and(|f| f.starts_with("starter-content/core/"))
            })
            .collect();
        // Each asset, its provenance record, and pack.ron, licenses.ron and ATTRIBUTION.md.
        assert_eq!(pack_lines.len(), 2 * assets + 3);
        assert!(pack_lines.iter().all(|l| l["license"] == "CC0-1.0"));
        let cube = lines
            .iter()
            .find(|l| l["file"] == "starter-content/core/meshes/cube.glb")
            .expect("the cube has a line");
        assert!(
            cube["credit"]
                .as_str()
                .is_some_and(|c| c.starts_with("Sphenisca Regia LLC; generated by")),
            "{cube}"
        );
        assert!(lines.iter().any(|l| l["license"] == "MIT-0"));
        let missing =
            call(&mut world, "content.starter_credits", json!({ "pack": "nope" })).expect_err("no such pack");
        assert_eq!(reason(&missing), "starter_pack_missing");
    }

    #[test]
    fn unknown_packs_and_bad_params_are_refused() {
        let mut world = World::new();
        let missing =
            call(&mut world, "starter.verify", json!({ "pack": "nope" })).expect_err("no such pack");
        assert_eq!(reason(&missing), "starter_pack_missing");
        assert_eq!(
            missing.data.as_ref().map(|d| d["code"].clone()),
            Some(json!("F0002"))
        );
        let bad = call(&mut world, "starter.verify", json!({ "pack": "../core" })).expect_err("bad id");
        assert_eq!(reason(&bad), "starter_params");
        let unknown = call(&mut world, "content.starter_list", json!({ "packs": "core" })).expect_err("typo");
        assert_eq!(reason(&unknown), "starter_params");
    }

    #[test]
    fn installed_state_and_list_refuse_absolute_and_drive_prefix_asset_ids() {
        let root = regia_test_utils::unique_temp_dir("agent-starter-escape");
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("create project");

        let outside = root.join("outside.bin");
        std::fs::write(&outside, b"outside secret bytes").expect("write outside file");
        let abs_id = outside.to_string_lossy().replace('\\', "/");

        let pack_root = starter::pack_dir(&root, "evil");
        std::fs::create_dir_all(&pack_root).expect("create pack root");
        let drive_id = "C:/outside.bin".to_owned();
        let drive_rel_id = "C:outside.bin".to_owned();
        let rel_escape = "../../outside.bin".to_owned();

        // Populate matching files inside the project and pack on Unix for the drive-prefix ids so
        // an unguarded join would report "installed" and non-zero bytes.
        #[cfg(unix)]
        for id in [&drive_id, &drive_rel_id] {
            for base in [&pack_root, &project.join(INSTALL_DIR)] {
                let p = base.join(id);
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).expect("create dir");
                }
                std::fs::write(&p, b"outside secret bytes").expect("write file");
            }
        }

        let mut classes = std::collections::BTreeMap::new();
        classes.insert(
            "textures".into(),
            vec![
                abs_id.clone(),
                rel_escape.clone(),
                drive_id.clone(),
                drive_rel_id.clone(),
            ],
        );
        let manifest = starter::PackManifest {
            format_version: starter::STARTER_FORMAT_VERSION,
            id: "evil".into(),
            version: "0.1.0".into(),
            min_engine: "0.9".into(),
            budget: starter::PackBudget {
                source_mb: 1,
                cooked_mb: 1,
                per_class: std::collections::BTreeMap::new(),
            },
            classes,
            locales_covered: vec!["en".into()],
        };
        std::fs::write(
            pack_root.join(starter::PACK_FILE),
            starter::to_ron(&manifest).expect("serialize manifest"),
        )
        .expect("write pack.ron");
        let licenses = starter::LicenseManifest {
            format_version: starter::STARTER_FORMAT_VERSION,
            entries: Vec::new(),
            licenses: std::collections::BTreeMap::new(),
            summary: std::collections::BTreeMap::new(),
        };
        std::fs::write(
            pack_root.join(starter::LICENSES_FILE),
            starter::to_ron(&licenses).expect("serialize licenses"),
        )
        .expect("write licenses.ron");
        std::fs::write(
            pack_root.join(starter::ATTRIBUTION_FILE),
            starter::render_attribution(&licenses),
        )
        .expect("write ATTRIBUTION.md");

        let pack = starter::open_pack_dir(&pack_root).expect("open evil pack");
        let listed = list_pack(Some(&project), &pack);
        let assets = listed["assets"].as_array().expect("assets array");
        assert_eq!(assets.len(), 4);
        for item in assets {
            let id = item["id"].as_str().expect("id");
            assert_eq!(item["bytes"], 0, "content.starter_list must not stat {id}");
            assert_eq!(
                item["installed"], "missing",
                "content.starter_list must return missing for {id}"
            );
            assert!(
                item["license"].is_null(),
                "content.starter_list must not read provenance for {id}"
            );
        }

        let verified = verify_pack(&pack);
        assert_eq!(verified["ok"], false);
        let problems = verified["problems"].as_array().expect("problems array");
        for id in [&abs_id, &rel_escape, &drive_id, &drive_rel_id] {
            let found = problems
                .iter()
                .find(|p| p["asset"] == *id && p["code"] == "starter_pack_corrupt")
                .unwrap_or_else(|| panic!("expected starter_pack_corrupt for {id}: {problems:#?}"));
            let detail = found["detail"].as_str().unwrap_or_default();
            assert!(
                !detail.starts_with("cannot read the asset"),
                "{id} must be rejected before reading: {detail}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
