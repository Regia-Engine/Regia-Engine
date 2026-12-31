// SPDX-License-Identifier: MPL-2.0
//! `foliage.plant { asset }` (spec 141 § 12, ADR-10974, `book/agents/foliage-dynamics.md`): a
//! plant's dynamics model read from the project. `asset` is a project-relative `.plantdyn.bin` (the
//! cooked modal model) or `.plantdyn.ron` (the source; its cooked `.plantdyn.bin` beside it is read
//! too when present). The answer lists the bones, the modes with `hz` and `zeta`, the mass and the
//! preset. Read-only; the per-instance state (`entity`) needs the run-time simulation (spec 141).
//!
//! Errors: `F0002` (`data.reason` `missing_param` or `bad_path`), `F0003` (`not_found`), and the
//! file's own code: `foliage_not_a_plant`, `foliage_rig_too_large`, `foliage_unknown_preset`,
//! `plantdyn_version`, `plantdyn_parse`, `plantdyn_invalid`.

use regia_app::prelude::*;
use regia_render::foliage_dynamics::{
    NO_PARENT, PLANTDYN_BIN_FORMAT_VERSION, PLANTDYN_BIN_SUFFIX, PLANTDYN_RON_FORMAT_VERSION,
    PLANTDYN_RON_SUFFIX, PlantBindingSource, PlantDynError, PlantDynSource, PlantDynamics,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const METHOD: &str = "foliage.plant";

/// Largest file read (a 256-bone model with a large binding stream is a few MB).
const MAX_FILE_BYTES: u64 = 64 << 20;

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(
        protocol::INVALID_PARAMS,
        "F0002",
        message,
        "pass `asset`: a project-relative .plantdyn.bin or .plantdyn.ron (see book/agents/foliage-dynamics.md)",
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("param".into(), json!("asset"));
    }
    error
}

fn file_error(path: &str, e: &PlantDynError) -> RpcError {
    let hint = match e {
        PlantDynError::NotAPlant(_) => "pass a .plantdyn.bin or .plantdyn.ron",
        PlantDynError::RigTooLarge { .. } => "lower the bone budget or merge bones: at most 256 per plant",
        PlantDynError::UnknownPreset(_) => "use a preset from book/agents/foliage-dynamics.md",
        PlantDynError::Version { .. } => {
            "re-cook the plant with this build (regia upgrade-project for a source)"
        }
        PlantDynError::Parse(_) | PlantDynError::Invalid(_) => {
            "re-cook the plant; the message names the field"
        }
    };
    RpcError::new(
        protocol::INVALID_PARAMS,
        e.code(),
        format!("{METHOD}: {path}: {e}"),
        hint,
    )
}

/// Reads a project file named by the caller: a regular file of at most `MAX_FILE_BYTES`. A link,
/// FIFO or device in its place is refused before any read, so the dispatch (which holds the world)
/// can neither block on a FIFO nor read an endless device into memory.
fn read(full: &std::path::Path, rel: &str) -> Result<Vec<u8>, RpcError> {
    let unreadable = |reason: &str, why: &str| {
        let mut error = RpcError::new(
            protocol::NOT_FOUND,
            "F0003",
            format!("{METHOD}: {rel}: {why}"),
            "check the path with assets.list",
        );
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("reason".into(), json!(reason));
        }
        error
    };
    crate::confined_fs::read_regular_capped(full, MAX_FILE_BYTES).map_err(
        |e| match std::fs::symlink_metadata(full) {
            Ok(meta) if e.kind() == std::io::ErrorKind::InvalidData && meta.is_file() => file_error(
                rel,
                &PlantDynError::Invalid(format!("{} bytes, at most {MAX_FILE_BYTES}", meta.len())),
            ),
            Ok(meta) if !meta.is_file() => unreadable(
                "not_regular",
                "is a link, directory, FIFO or device, not a regular file",
            ),
            _ => unreadable("not_found", "cannot be read"),
        },
    )
}

/// The cooked model as the method reports it.
pub(crate) fn cooked_json(model: &PlantDynamics) -> Value {
    let bones: Vec<Value> = model
        .bones
        .iter()
        .map(|b| {
            json!({
                "parent": (b.parent != NO_PARENT).then_some(b.parent),
                "depth": b.depth,
                "pivot": b.pivot,
                "tip": b.tip,
                "length_m": b.length(),
                "radius_m": b.radius_m,
                "mass_kg": b.mass_kg,
                "stiffness": b.stiffness,
                "drag_area_m2": b.drag_area_m2,
                "capsule_radius_m": b.capsule_radius_m,
                "sample": b.sample,
            })
        })
        .collect();
    let modes: Vec<Value> = model
        .modes
        .iter()
        .enumerate()
        .map(|(k, m)| json!({ "hz": model.frequency_hz(k), "zeta": m.zeta }))
        .collect();
    json!({
        "preset": model.preset,
        "bones": bones,
        "bone_count": model.bones.len(),
        "modes": modes,
        "mass_kg": model.total_mass_kg,
        "samples": model.sample_points,
        "vertices": model.binding.len(),
        "clusters": model.cluster_groups.cluster_group.len(),
        "groups": model.cluster_groups.group_count,
        "cylinder": { "base": model.cylinder.base, "radius": model.cylinder.radius, "height": model.cylinder.height },
        "breakable": model.params.breakable,
    })
}

fn binding_name(b: &PlantBindingSource) -> &'static str {
    match b {
        PlantBindingSource::PlantExport => "plant_export",
        PlantBindingSource::Skin { .. } => "skin",
        PlantBindingSource::AutoRig { .. } => "auto_rig",
    }
}

/// `foliage.plant { asset }`: the bones, modes (`hz`, `zeta`), mass and preset of a plant's
/// dynamics model.
///
/// # Errors
///
/// `F0002` (`missing_param`, `bad_path`), `F0003` (`not_found`, `not_regular`), or the file's code.
pub fn plant(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!(target: "regia_agent", "foliage_plant").entered();
    let rel = match params.get("asset") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        None | Some(Value::Null) => {
            return Err(refused(
                "missing_param",
                format!("{METHOD}: `asset` (a project-relative .plantdyn.bin or .plantdyn.ron) is required"),
            ));
        }
        Some(_) => return Err(RpcError::wrong_type("asset", "a string")),
    };
    let lower = rel.to_ascii_lowercase();
    let is_bin = lower.ends_with(PLANTDYN_BIN_SUFFIX);
    let is_ron = lower.ends_with(PLANTDYN_RON_SUFFIX);
    let Ok(rel_path) = regia_core::project_path::check_relative(rel) else {
        return Err(refused(
            "bad_path",
            format!("{METHOD}: {rel:?} is not a project-relative path (no `..`, not absolute)"),
        ));
    };
    if !is_bin && !is_ron {
        return Err(file_error(
            rel,
            &PlantDynError::NotAPlant("the name ends in neither .plantdyn.bin nor .plantdyn.ron".into()),
        ));
    }
    let root = crate::req_path::project_root(world);
    let full = root.join(rel_path);
    // `read` refuses a link at the file itself; a linked folder above it must stay in the project.
    if full
        .parent()
        .is_some_and(|dir| regia_core::project_path::check_under_root(&root, dir).is_err())
    {
        return Err(refused(
            "bad_path",
            format!("{METHOD}: {rel:?} leads outside the project"),
        ));
    }
    let bytes = read(&full, rel)?;
    if is_bin {
        let model = PlantDynamics::from_bytes(&bytes).map_err(|e| file_error(rel, &e))?;
        let mut out = cooked_json(&model);
        if let Value::Object(map) = &mut out {
            map.insert("asset".into(), json!(rel));
            map.insert("kind".into(), json!("cooked"));
            map.insert("cooked".into(), json!(true));
            map.insert("format_version".into(), json!(PLANTDYN_BIN_FORMAT_VERSION));
            map.insert("source".into(), Value::Null);
        }
        return Ok(out);
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| file_error(rel, &PlantDynError::NotAPlant("not UTF-8 text".into())))?;
    let doc = PlantDynSource::from_ron_str(text).map_err(|e| file_error(rel, &e))?;
    let source = json!({
        "mesh": doc.mesh,
        "binding": binding_name(&doc.binding),
        "preset": doc.preset,
        "bone_budget": doc.bone_budget,
        "modes": doc.modes,
        "skeleton_bones": doc.skeleton.len(),
        "overrides": doc.overrides.len(),
    });
    // The cooked model beside the source, when it is there.
    let cooked_rel = format!(
        "{}{PLANTDYN_BIN_SUFFIX}",
        &rel[..rel.len() - PLANTDYN_RON_SUFFIX.len()]
    );
    let cooked_full = full.with_file_name(
        full.file_name()
            .and_then(|n| n.to_str())
            .map(|n| {
                format!(
                    "{}{PLANTDYN_BIN_SUFFIX}",
                    &n[..n.len().saturating_sub(PLANTDYN_RON_SUFFIX.len())]
                )
            })
            .unwrap_or_default(),
    );
    let mut out = if cooked_full.is_file() {
        let bytes = read(&cooked_full, &cooked_rel)?;
        let model = PlantDynamics::from_bytes(&bytes).map_err(|e| file_error(&cooked_rel, &e))?;
        let mut v = cooked_json(&model);
        if let Value::Object(map) = &mut v {
            map.insert("cooked".into(), json!(true));
        }
        v
    } else {
        json!({
            "preset": doc.preset,
            "cooked": false,
            "bones": [],
            "bone_count": doc.skeleton.len(),
            "modes": [],
            "mass_kg": Value::Null,
        })
    };
    if let Value::Object(map) = &mut out {
        map.insert("asset".into(), json!(rel));
        map.insert("kind".into(), json!("source"));
        map.insert("format_version".into(), json!(PLANTDYN_RON_FORMAT_VERSION));
        map.insert("source".into(), source);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use regia_render::foliage_dynamics::{
        ClusterGroupBounds, PlantBone, PlantCylinder, PlantMode, PlantRuntimeParams, PlantSourceBone,
        VertexBinding,
    };

    use super::*;

    fn world_in(dir: &std::path::Path) -> World {
        let mut world = World::new();
        let server = regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
            project_root: dir.to_path_buf(),
            platform: std::env::consts::OS.to_string(),
            content_dir: None,
        })
        .expect("opens");
        world.insert_resource(server);
        world
    }

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn model() -> PlantDynamics {
        PlantDynamics {
            preset: "reed".into(),
            params: PlantRuntimeParams {
                drag_coefficient: 0.9,
                reconfiguration_exponent: -0.6,
                leaf_width_m: 0.02,
                alpha_max_rad: 1.3,
                modulus_of_rupture_pa: 3.0e7,
                breakable: false,
            },
            bones: vec![PlantBone {
                parent: NO_PARENT,
                pivot: [0.0; 3],
                tip: [0.0, 1.0, 0.0],
                axis0: [0.0, 0.0, -1.0],
                radius_m: 0.01,
                capsule_radius_m: 0.01,
                mass_kg: 0.2,
                stiffness: 3.0,
                drag_area_m2: 0.02,
                center_of_pressure: [0.0, 0.5, 0.0],
                section_modulus_m3: 7.9e-7,
                sample: 0,
                depth: 0,
            }],
            total_mass_kg: 0.2,
            cylinder: PlantCylinder {
                base: [0.0; 3],
                radius: 0.01,
                height: 1.0,
            },
            sample_points: vec![[0.0, 0.5, 0.0]],
            modes: vec![PlantMode {
                omega: std::f32::consts::TAU * 2.0,
                zeta: 0.08,
                participation: [0.1, 0.0, 0.0],
            }],
            angle_shapes: vec![[1.0, 0.0]],
            displacement_shapes: vec![[1.0, 0.0, 0.0]],
            wind_projections: vec![[0.5, 0.0, 0.0]],
            residual: vec![[[0.0; 3]; 2]],
            cluster_groups: ClusterGroupBounds::default(),
            binding: vec![VertexBinding {
                bone: 0,
                parent_weight: 0,
            }],
        }
    }

    #[test]
    fn foliage_plant_reads_cooked_and_source() {
        let dir = regia_test_utils::unique_temp_dir("foliage-plant");
        std::fs::create_dir_all(dir.join("plants")).expect("dir");
        std::fs::write(dir.join("plants/reed.plantdyn.bin"), model().to_bytes()).expect("bin");
        let mut world = world_in(&dir);
        let cooked = plant(&mut world, &json!({ "asset": "plants/reed.plantdyn.bin" })).expect("cooked");
        crate::contract::assert_result_named(METHOD, &cooked);
        assert_eq!(cooked["kind"], "cooked");
        assert_eq!(cooked["preset"], "reed");
        assert_eq!(cooked["bone_count"], 1);
        assert_eq!(cooked["bones"][0]["parent"], Value::Null);
        let hz = cooked["modes"][0]["hz"].as_f64().expect("hz");
        assert!((hz - 2.0).abs() < 1e-5, "{hz}");
        assert!((cooked["modes"][0]["zeta"].as_f64().expect("zeta") - 0.08).abs() < 1e-6);
        assert!((cooked["mass_kg"].as_f64().expect("mass") - 0.2).abs() < 1e-6);

        // A source beside its cooked model reads both.
        let doc = PlantDynSource::new("plants/reed.glb", PlantBindingSource::PlantExport, "reed");
        std::fs::write(
            dir.join("plants/reed.plantdyn.ron"),
            doc.to_ron_string().expect("ron"),
        )
        .expect("ron file");
        let source = plant(&mut world, &json!({ "asset": "plants/reed.plantdyn.ron" })).expect("source");
        crate::contract::assert_result_named(METHOD, &source);
        assert_eq!(source["kind"], "source");
        assert_eq!(source["cooked"], true);
        assert_eq!(source["source"]["binding"], "plant_export");
        assert_eq!(source["source"]["bone_budget"], 64);
        assert_eq!(
            source["modes"][0]["zeta"]
                .as_f64()
                .map(|z| (z - 0.08).abs() < 1e-6),
            Some(true)
        );
        // A source alone: not cooked, no modes.
        std::fs::write(
            dir.join("plants/lone.plantdyn.ron"),
            doc.to_ron_string().expect("ron"),
        )
        .expect("lone");
        let lone = plant(&mut world, &json!({ "asset": "plants/lone.plantdyn.ron" })).expect("lone");
        assert_eq!(lone["cooked"], false);
        assert_eq!(lone["modes"], json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foliage_plant_defaults_and_codes() {
        let dir = regia_test_utils::unique_temp_dir("foliage-plant-codes");
        std::fs::create_dir_all(dir.join("plants")).expect("dir");
        let mut world = world_in(&dir);
        // No asset: F0002 missing_param; a bad path: bad_path; a missing file: F0003.
        let err = plant(&mut world, &json!({})).expect_err("no asset");
        assert_eq!(
            (code(&err), reason(&err)),
            ("F0002".into(), "missing_param".into())
        );
        let err = plant(&mut world, &json!({ "asset": "../x.plantdyn.bin" })).expect_err("escape");
        assert_eq!(reason(&err), "bad_path");
        let err = plant(&mut world, &json!({ "asset": "plants/none.plantdyn.bin" })).expect_err("missing");
        assert_eq!((code(&err), reason(&err)), ("F0003".into(), "not_found".into()));

        // foliage_not_a_plant: another file type, and a .plantdyn.bin with the wrong magic.
        std::fs::write(dir.join("plants/tree.glb"), b"glTF").expect("glb");
        let err = plant(&mut world, &json!({ "asset": "plants/tree.glb" })).expect_err("glb");
        assert_eq!(code(&err), "foliage_not_a_plant");
        crate::contract::assert_listed(METHOD, "foliage_not_a_plant");
        std::fs::write(dir.join("plants/fake.plantdyn.bin"), b"FVOX\x01\0\0\0rest").expect("fake");
        let err = plant(&mut world, &json!({ "asset": "plants/fake.plantdyn.bin" })).expect_err("fake");
        assert_eq!(code(&err), "foliage_not_a_plant");

        // foliage_rig_too_large: a source skeleton of 257 bones.
        let mut doc = PlantDynSource::new("plants/big.glb", PlantBindingSource::PlantExport, "conifer");
        doc.skeleton = (0..257u16)
            .map(|i| PlantSourceBone {
                parent: i.checked_sub(1),
                branch: 0,
                pivot: [0.0, f32::from(i) * 0.01, 0.0],
                tip: [0.0, f32::from(i + 1) * 0.01, 0.0],
                radius_m: 0.01,
            })
            .collect();
        std::fs::write(
            dir.join("plants/big.plantdyn.ron"),
            doc.to_ron_string().expect("ron"),
        )
        .expect("big");
        let err = plant(&mut world, &json!({ "asset": "plants/big.plantdyn.ron" })).expect_err("too large");
        assert_eq!(code(&err), "foliage_rig_too_large");
        crate::contract::assert_listed(METHOD, "foliage_rig_too_large");
        // And in a cooked file's header.
        let mut bytes = model().to_bytes();
        let at = 4 + 4 + 1 + "reed".len() + 5 * 4 + 1;
        bytes[at..at + 2].copy_from_slice(&300u16.to_le_bytes());
        std::fs::write(dir.join("plants/big.plantdyn.bin"), bytes).expect("big bin");
        let err = plant(&mut world, &json!({ "asset": "plants/big.plantdyn.bin" })).expect_err("too large");
        assert_eq!(code(&err), "foliage_rig_too_large");

        // An unknown preset and a newer version.
        let doc = PlantDynSource::new("plants/x.glb", PlantBindingSource::PlantExport, "reed");
        let text = doc.to_ron_string().expect("ron");
        std::fs::write(
            dir.join("plants/odd.plantdyn.ron"),
            text.replace("\"reed\"", "\"cactus\""),
        )
        .expect("odd");
        let err = plant(&mut world, &json!({ "asset": "plants/odd.plantdyn.ron" })).expect_err("preset");
        assert_eq!(code(&err), "foliage_unknown_preset");
        crate::contract::assert_listed(METHOD, "foliage_unknown_preset");
        std::fs::write(
            dir.join("plants/new.plantdyn.ron"),
            text.replacen("format_version: 1", "format_version: 9", 1),
        )
        .expect("new");
        let err = plant(&mut world, &json!({ "asset": "plants/new.plantdyn.ron" })).expect_err("newer");
        assert_eq!(code(&err), "plantdyn_version");
        crate::contract::assert_listed(METHOD, "plantdyn_version");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The read takes only a regular file of at most `MAX_FILE_BYTES`: a directory or a link in
    /// its place is `F0003` `not_regular` (the type is checked before any open, so a FIFO or a
    /// device cannot block or flood the dispatch), and an oversized file is refused by its size.
    #[test]
    fn foliage_plant_reads_only_regular_files_within_the_cap() {
        let dir = regia_test_utils::unique_temp_dir("foliage-plant-regular");
        std::fs::create_dir_all(dir.join("plants/dir.plantdyn.bin")).expect("dir");
        let mut world = world_in(&dir);
        let err = plant(&mut world, &json!({ "asset": "plants/dir.plantdyn.bin" })).expect_err("dir");
        assert_eq!((code(&err), reason(&err)), ("F0003".into(), "not_regular".into()));

        let real = dir.join("plants/real.plantdyn.bin");
        std::fs::write(&real, model().to_bytes()).expect("real");
        plant(&mut world, &json!({ "asset": "plants/real.plantdyn.bin" })).expect("control: the file reads");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, dir.join("plants/link.plantdyn.bin")).expect("link");
            let err = plant(&mut world, &json!({ "asset": "plants/link.plantdyn.bin" })).expect_err("link");
            assert_eq!((code(&err), reason(&err)), ("F0003".into(), "not_regular".into()));
        }

        // A sparse file one byte over the cap: refused by its size, never read.
        let big = std::fs::File::create(dir.join("plants/huge.plantdyn.bin")).expect("huge");
        big.set_len(MAX_FILE_BYTES + 1).expect("sparse length");
        drop(big);
        let err = plant(&mut world, &json!({ "asset": "plants/huge.plantdyn.bin" })).expect_err("huge");
        assert_eq!(code(&err), "plantdyn_invalid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A linked folder inside the project does not lead the read out of it.
    #[cfg(unix)]
    #[test]
    fn a_plant_behind_a_linked_folder_is_refused() {
        let base = regia_test_utils::unique_temp_dir("foliage-linked-folder");
        let project = base.join("project");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(base.join("outside")).expect("outside");
        std::fs::write(base.join("outside/a.plantdyn.bin"), model().to_bytes()).expect("plant");
        std::os::unix::fs::symlink(base.join("outside"), project.join("plants")).expect("link");
        let mut world = crate::path_testing::project_world(&project);
        let err = plant(&mut world, &json!({ "asset": "plants/a.plantdyn.bin" })).expect_err("linked");
        assert_eq!(reason(&err), "bad_path", "{err:?}");
        let mut world = world_in(&project);
        let err = plant(&mut world, &json!({ "asset": "plants/a.plantdyn.bin" })).expect_err("linked");
        assert_eq!(reason(&err), "bad_path", "{err:?}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
