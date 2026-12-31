// SPDX-License-Identifier: MPL-2.0
//! Writes the Retarget panel's bone map into a BVH source's import settings (ADR-13634,
//! `book/agents/retargeting.md`): the `.meta` `settings` gain `retarget: Some((target, skin,
//! bone_map, setup))`, the format the BVH importer reads. The cook's retargeted clip of that BVH
//! (`retarget/<clip>`) pairs exactly the joints the panel pairs instead of guessed humanoid roles, and
//! with the panel's saved `.retarget.ron` file as `setup` it is baked under the whole map: rest
//! offsets, skipped roles, scales and IK goals (ADR-16675).
//! The write is one file-only undo entry; `editor.retarget_write_bvh` and the panel's button share
//! it.

use regia_asset::import_rules::SettingsObject;
use regia_asset_pipeline::bvh_import::{BvhImportSettings, BvhRetarget, SetupFile, convert_bvh};

use super::*;
use crate::asset_ops_agent::{SettingsPlan, plan_import_settings};
use crate::command::{EditorCommand, UndoStack};

/// The bone map the panel's rows give: source joint → target joint for every row with both sides,
/// and the roles of the rows with one side only (left out).
///
/// # Errors
///
/// `retarget_not_open`, `retarget_bvh_empty_map` (no row has both sides), `retarget_bvh_joint_reused`
/// (one joint on two rows of the same side: the importer pairs each source joint with one target
/// joint and names each pair after its target joint).
pub fn bone_map(panel: &RetargetPanel) -> Result<(BTreeMap<String, String>, Vec<String>), PanelError> {
    panel.rigs()?;
    let mut map = BTreeMap::new();
    let mut targets = BTreeSet::new();
    let mut skipped = Vec::new();
    for row in panel.rows() {
        let (Some(source), Some(target)) = (row.source, row.target) else {
            skipped.push(row.role);
            continue;
        };
        if !targets.insert(target.clone()) {
            return Err(PanelError::new(
                "retarget_bvh_joint_reused",
                format!("target joint {target} is on two rows; give each target joint one row"),
            ));
        }
        if let Some(previous) = map.insert(source.clone(), target) {
            return Err(PanelError::new(
                "retarget_bvh_joint_reused",
                format!(
                    "source joint {source} is on two rows (to {previous} and to {}); give each source \
                     joint one row",
                    map[&source]
                ),
            ));
        }
    }
    if map.is_empty() {
        return Err(PanelError::new(
            "retarget_bvh_empty_map",
            "no row has both a source and a target joint (map the bones first)",
        ));
    }
    Ok((map, skipped))
}

/// A BVH retarget write checked and ready: the `.meta` bytes to write and what it pairs.
#[derive(Debug, Clone)]
pub(crate) struct BvhWrite {
    /// The settings write (paths, old and new `.meta` bytes).
    pub plan: SettingsPlan,
    /// The target file, project-relative.
    pub target: String,
    /// The target skin index.
    pub skin: usize,
    /// Source joint → target joint.
    pub bone_map: BTreeMap<String, String>,
    /// Roles left out (one side unmapped).
    pub skipped: Vec<String>,
    /// The `.retarget.ron` file the cook bakes under, project-relative.
    pub setup: Option<String>,
    /// The panel holds edits its setup file does not have.
    pub unsaved_edits: bool,
}

/// Which `.retarget.ron` file a write names.
#[derive(Debug, Clone, Default)]
pub(crate) enum SetupChoice {
    /// The panel's saved file when it has one in the project, else the one the settings name now.
    #[default]
    Panel,
    /// No setup: the joint pairs alone.
    Clear,
    /// This file (a resolved path).
    File(PathBuf),
}

/// `path` relative to `root` as a slash path, when it lies under it.
fn project_relative(root: &Path, path: &Path) -> Option<String> {
    let under = |root: &Path| path.strip_prefix(root).ok().map(crate::content::slash_path);
    under(root).or_else(|| {
        let canonical_root = root.canonicalize().ok()?;
        let canonical_path = path.canonicalize().ok()?;
        canonical_path
            .strip_prefix(&canonical_root)
            .ok()
            .map(crate::content::slash_path)
    })
}

fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

/// Checks a BVH retarget write without touching a file: the map, both files, the joints (the BVH
/// is imported with its current `.meta` settings, as the cook imports it) and the settings object.
/// `bvh` and `target` are resolved paths; `root` is the project.
///
/// # Errors
///
/// [`bone_map`]'s codes, `retarget_bvh_not_bvh`, `retarget_bvh_bad_target`,
/// `retarget_bvh_joint_missing`, `retarget_bvh_bad_setup` (the setup file cannot be read, does not fit
/// the rigs or pairs other joints than the panel), and [`plan_import_settings`]'s (`asset_not_imported`,
/// `asset_settings_invalid`).
pub(crate) fn plan(
    panel: &RetargetPanel,
    root: &Path,
    bvh: &Path,
    (target, skin): (&Path, usize),
    setup: &SetupChoice,
) -> Result<BvhWrite, RpcError> {
    let _span = tracing::info_span!("retarget_bvh_plan").entered();
    let (bone_map, skipped) = bone_map(panel).map_err(rpc)?;
    let bvh_rel = project_relative(root, bvh)
        .filter(|rel| extension_of(bvh) == "bvh" && rel.starts_with("assets/"))
        .ok_or_else(|| {
            rpc(PanelError::new(
                "retarget_bvh_not_bvh",
                format!("{} is not a .bvh file under assets/", bvh.display()),
            ))
        })?;
    let bad_target = |why: String| rpc(PanelError::new("retarget_bvh_bad_target", why));
    let target_rel = project_relative(root, target)
        .filter(|_| matches!(extension_of(target).as_str(), "glb" | "gltf"))
        .ok_or_else(|| {
            bad_target(format!(
                "{} is not a .glb or .gltf file in the project",
                target.display()
            ))
        })?;
    // The probe answers the path and `.meta` checks with the settings write's own codes.
    let probe = plan_import_settings(root, &bvh_rel, None)?;
    let meta = regia_asset::MetaSidecar::from_ron(&probe.old_meta).map_err(|e| {
        RpcError::invalid_params(format!("{} does not parse: {e}", probe.meta_path.display()))
    })?;
    let settings_invalid = |message: String| {
        crate::asset_ops_agent::reasoned("asset_settings_invalid", format!("{bvh_rel}: {message}"))
    };
    let current = BvhImportSettings::try_from_meta_string(meta.settings.as_deref())
        .map_err(|e| settings_invalid(e.to_string()))?;
    let bytes = regia_agent::confined_fs::read(bvh)
        .map_err(|e| RpcError::internal(format!("cannot read {bvh_rel}: {e}")))?;
    let stem = bvh.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let import = convert_bvh(&bytes, stem, &current).map_err(|e| {
        rpc(PanelError::new(
            "retarget_bvh_not_bvh",
            format!("{bvh_rel} does not import: {e}"),
        ))
    })?;
    let target_bytes = regia_agent::confined_fs::read(target)
        .map_err(|e| bad_target(format!("cannot read {target_rel}: {e}")))?;
    let skins = regia_asset_pipeline::gltf_anim::import_gltf_animation_with_base(
        &target_bytes,
        target.parent(),
        &regia_asset_pipeline::gltf_anim::GltfAnimSettings::default(),
    )
    .map_err(|e| bad_target(format!("{target_rel} does not import: {e}")))?
    .skins;
    let count = skins.len();
    let target_skeleton = skins
        .into_iter()
        .nth(skin)
        .ok_or_else(|| bad_target(format!("{target_rel} has no skin {skin} (it has {count})")))?
        .skeleton;
    let missing = |names: &[String], joint: &str| !names.iter().any(|n| n == joint);
    for (source_joint, target_joint) in &bone_map {
        let (side, joint, file) = if missing(&import.skeleton.joint_names, source_joint) {
            ("source", source_joint, &bvh_rel)
        } else if missing(&target_skeleton.joint_names, target_joint) {
            ("target", target_joint, &target_rel)
        } else {
            continue;
        };
        return Err(rpc(PanelError::new(
            "retarget_bvh_joint_missing",
            format!("{side} joint {joint} is not in {file}"),
        )));
    }
    let bad_setup = |why: String| rpc(PanelError::new("retarget_bvh_bad_setup", why));
    let named = match setup {
        SetupChoice::Panel => panel.path.as_deref().and_then(|p| project_relative(root, p)),
        SetupChoice::Clear => None,
        SetupChoice::File(path) => Some(
            project_relative(root, path)
                .ok_or_else(|| bad_setup(format!("{} is not in the project", path.display())))?,
        ),
    };
    if let Some(path) = &named {
        // The cook's own check, before anything is written.
        SetupFile::read(root, path)
            .and_then(|file| file.retargeter(&import.skeleton, &target_skeleton, &bone_map))
            .map_err(|e| bad_setup(format!("{e} (save the map first if the panel has unsaved edits)")))?;
    }
    let setup = match setup {
        // A file the panel does not own stays as the settings have it; the cook reports a bad one.
        SetupChoice::Panel => named.or_else(|| current.retarget.as_ref().and_then(|r| r.setup.clone())),
        SetupChoice::Clear | SetupChoice::File(_) => named,
    };
    let retarget = BvhRetarget {
        target: target_rel.clone(),
        skin,
        bone_map: bone_map.clone(),
        setup: setup.clone(),
    };
    let value = ron::to_string(&Some(retarget))
        .map_err(|e| RpcError::internal(format!("cannot write the retarget settings: {e}")))?;
    let mut object = SettingsObject::parse(meta.settings.as_deref().unwrap_or_default())
        .map_err(|e| settings_invalid(format!("the current settings are not a settings object: {e}")))?;
    object.merge(&SettingsObject {
        fields: vec![("retarget".to_string(), value)],
        attributes: Vec::new(),
    });
    let plan = plan_import_settings(root, &bvh_rel, Some(&object.to_ron()))?;
    Ok(BvhWrite {
        plan,
        target: target_rel,
        skin,
        bone_map,
        skipped,
        setup,
        unsaved_edits: panel.dirty,
    })
}

/// The undo entry of a BVH retarget write: the `.meta` before and after. File-only, so it never
/// marks the level dirty; the next cook follows the restored settings.
pub struct WriteBvhRetarget {
    label: String,
    meta_path: PathBuf,
    old: Vec<u8>,
    new: Vec<u8>,
    applied: bool,
}

impl WriteBvhRetarget {
    fn put(&mut self, world: &mut World, bytes_new: bool) {
        let (bytes, verb) = if bytes_new {
            (&self.new, "redo")
        } else {
            (&self.old, "undo")
        };
        if let Err(e) = crate::atomic_write::write_atomic(&self.meta_path, bytes) {
            tracing::warn!(target: "regia_editor", "{verb} {}: {e}", self.label);
        }
        self.applied = bytes_new;
        crate::content_index::invalidate(world);
    }
}

impl EditorCommand for WriteBvhRetarget {
    fn apply(&mut self, world: &mut World) {
        if !self.applied {
            self.put(world, true);
        }
    }

    fn revert(&mut self, world: &mut World) {
        if self.applied {
            self.put(world, false);
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

/// Writes `write`'s `.meta` as one undo entry, then runs the incremental cook so the retargeted
/// clip follows the map. Answers the `editor.retarget_write_bvh` result.
///
/// # Errors
///
/// `retarget_bvh_io`: the `.meta` cannot be written (nothing changed); a cook that cannot start is
/// `F0001`.
pub(crate) fn write(world: &mut World, write: BvhWrite) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("retarget_bvh_write").entered();
    let plan = &write.plan;
    crate::atomic_write::write_atomic(&plan.meta_path, &plan.new_meta).map_err(|e| {
        rpc(PanelError::new(
            "retarget_bvh_io",
            format!("cannot write {}: {e} (nothing changed)", plan.meta_path.display()),
        ))
    })?;
    crate::content_index::invalidate(world);
    let report = crate::asset_ops_agent::cook_for_job(&plan.root);
    // Capture the post-cook `.meta` so redo keeps any `retarget/*` sub-assets the cook registered.
    let new_after = regia_agent::confined_fs::read(&plan.meta_path).unwrap_or_else(|_| plan.new_meta.clone());
    let command = WriteBvhRetarget {
        label: format!("Retarget {} to {}", plan.rel, write.target),
        meta_path: plan.meta_path.clone(),
        old: plan.old_meta.clone(),
        new: new_after,
        applied: true,
    };
    {
        let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
        stack.seal();
        stack.push(Box::new(command));
        stack.seal();
    }
    let mut report = report.map_err(RpcError::internal)?;
    // The cook lists every raw file under `assets/`, the saved `.retarget.ron` among them; those ship
    // as they are and are not failures of this write.
    report
        .errors
        .retain(|(_, error)| !crate::launch::is_benign_cook_error(error));
    let mut result = plan.result(&report);
    result["target"] = json!(write.target);
    result["skin"] = json!(write.skin);
    result["bone_map"] = json!(write.bone_map);
    result["skipped_roles"] = json!(write.skipped);
    result["setup"] = json!(write.setup);
    result["unsaved_edits"] = json!(write.unsaved_edits);
    Ok(result)
}

/// Resolves the method's (or the panel's) paths: `bvh` defaults to the source rig and `target` to
/// the target rig when they name such files.
fn request_paths(
    world: &World,
    bvh: Option<&str>,
    target: Option<&str>,
) -> Result<(PathBuf, PathBuf), RpcError> {
    let panel = world.get_resource::<RetargetPanel>();
    let rig_name = |pick: fn(&RetargetPanel) -> Option<&RetargetRig>| {
        panel
            .and_then(pick)
            .map(|r| r.name.clone())
            .filter(|n| !RetargetRig::is_builtin(n))
    };
    let bvh = bvh
        .map(str::to_string)
        .or_else(|| rig_name(|p| p.source.as_ref()))
        .ok_or_else(|| {
            rpc(PanelError::new(
                "retarget_bvh_not_bvh",
                "`bvh` is required: the source rig is not a .bvh file",
            ))
        })?;
    let target = target
        .map(str::to_string)
        .or_else(|| rig_name(|p| p.target.as_ref()))
        .ok_or_else(|| {
            rpc(PanelError::new(
                "retarget_bvh_bad_target",
                "`target` is required: the target rig is not a .glb or .gltf file",
            ))
        })?;
    Ok((
        crate::agent_ext::document_request_path(world, "bvh", &bvh)?,
        crate::agent_ext::document_request_path(world, "target", &target)?,
    ))
}

/// Plans and writes with the panel's map: the shared path of the method and the panel button.
///
/// # Errors
///
/// As [`plan`] and [`write`].
pub(crate) fn plan_and_write(
    world: &mut World,
    bvh: Option<&str>,
    target: Option<&str>,
    skin: usize,
    setup: &SetupChoice,
) -> Result<Value, RpcError> {
    let (bvh, target) = request_paths(world, bvh, target)?;
    let root = crate::agent_ext::agent_root(world);
    let planned = {
        let panel = world.get_resource_or_insert_with(RetargetPanel::default);
        plan(&panel, &root, &bvh, (&target, skin), setup)?
    };
    write(world, planned)
}

/// `editor.retarget_write_bvh { bvh?, target?, skin?, setup? }`.
fn retarget_write_bvh(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let text = |key: &str| params.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let skin = match params.get("skin") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .and_then(|s| usize::try_from(s).ok())
            .ok_or_else(|| {
                rpc(PanelError::new(
                    "retarget_bvh_bad_target",
                    "`skin` must be a skin index (0 or more)",
                ))
            })?,
    };
    let setup = match params.get("setup") {
        None => SetupChoice::Panel,
        Some(Value::Null) => SetupChoice::Clear,
        Some(Value::String(path)) if !path.is_empty() => {
            SetupChoice::File(crate::agent_ext::document_request_path(world, "setup", path)?)
        }
        Some(_) => {
            return Err(rpc(PanelError::new(
                "retarget_bvh_bad_setup",
                "`setup` must be a .retarget.ron path, or null for none",
            )));
        }
    };
    plan_and_write(world, text("bvh"), text("target"), skin, &setup)
}

const WRITE_BVH_PARAMS: &[ParamSchema] = &[
    param(
        "bvh",
        "string",
        false,
        "The .bvh source under assets/ (default: the source rig).",
    ),
    param(
        "target",
        "string",
        false,
        "The .glb/.gltf whose skin the clip is retargeted to (default: the target rig).",
    ),
    param(
        "skin",
        "integer",
        false,
        "The target file's skin index (default 0).",
    ),
    param(
        "setup",
        "string|null",
        false,
        "The .retarget.ron file the cook bakes under (default: the panel's saved file, else the one the \
         settings name; null: none).",
    ),
];

/// The `editor.retarget_write_bvh` schema and handler.
pub(super) fn method() -> (MethodSchema, Handler) {
    (
        MethodSchema {
            name: "editor.retarget_write_bvh",
            tool: "retarget_write_bvh",
            description: "Write the bone map into a BVH source's import settings: its .meta `retarget` \
                becomes the target file, the skin and the map's joint pairs (source joint to target joint, \
                rows with both sides), so the cook's retargeted clip of that BVH uses this map instead of \
                guessed humanoid roles. `setup` becomes the panel's saved .retarget.ron file, and the cook bakes \
                under it: rest offsets, skipped roles, scales and IK goals. Save the map first \
                (editor.retarget_save): `unsaved_edits` is true when the panel has edits the file lacks. Other \
                settings are kept. One undo entry; the project is cooked after the write.",
            params: WRITE_BVH_PARAMS,
            result: "{ path, settings, cooked, skipped, errors: [{ path, error }], target, skin, bone_map, \
                skipped_roles, setup, unsaved_edits }",
            mutating: true,
            permission: Permission::Assets,
        },
        retarget_write_bvh as Handler,
    )
}

/// The panel button's outcome line.
pub(super) fn status_line(outcome: Result<Value, RpcError>) -> String {
    match outcome {
        Ok(result) => {
            let pairs = result["bone_map"].as_object().map_or(0, serde_json::Map::len);
            let path = result["path"].as_str().unwrap_or_default().to_string();
            let written = match result["errors"].as_array().map_or(0, Vec::len) {
                0 => tr!(
                    "ed-anim-bvh-map-written",
                    "Wrote { $count } bone pairs into { $path }",
                    count = pairs,
                    path = path
                ),
                errors => tr!(
                    "ed-anim-bvh-map-written-cook-errors",
                    "Wrote { $count } bone pairs into { $path }; the cook reported { $errors } errors",
                    count = pairs,
                    path = path,
                    errors = errors
                ),
            };
            if result["unsaved_edits"] == json!(true) {
                let unsaved = tr!(
                    "ed-anim-bvh-map-unsaved",
                    "The panel has unsaved edits: save the map and write it again to bake them."
                );
                return format!("{written}. {unsaved}");
            }
            written
        }
        Err(error) => error.message,
    }
}

#[cfg(test)]
mod tests;
