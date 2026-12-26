// SPDX-License-Identifier: MPL-2.0
//! The saved retarget setup of a BVH import ([`BvhRetarget::setup`], ADR-14068, ADR-16675): reading
//! the `.retarget.ron` file, pairing the BVH skeleton with the target under it, and the files a BVH
//! source's cook reads besides the source.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_animation::retarget::Retargeter;
use regia_animation::retarget_setup::RetargetSetup;
use regia_animation::{AnimationClip, Skeleton};

use super::{BvhError, BvhImport, BvhImportSettings};

/// A `.retarget.ron` file read for a BVH retarget.
#[derive(Clone, Debug, PartialEq)]
pub struct SetupFile {
    /// The project-relative path as the import settings name it.
    pub path: String,
    /// The parsed setup.
    pub setup: RetargetSetup,
    /// blake3 of the file's bytes, an input of the cook key.
    pub hash: [u8; 32],
}

impl SetupFile {
    /// Reads the setup `path` (project-relative) of the project at `project_root`.
    ///
    /// # Errors
    ///
    /// [`BvhError::Retarget`] naming the path when it leaves the project, cannot be read or is not a
    /// valid `.retarget.ron` file.
    pub fn read(project_root: &Path, path: &str) -> Result<Self, BvhError> {
        let refuse = |why: String| BvhError::Retarget(format!("setup {path:?}: {why}"));
        let file = crate::cook::join_bounded(project_root, path, Some(project_root)).map_err(refuse)?;
        let bytes = std::fs::read(&file).map_err(|e| refuse(format!("cannot read it: {e}")))?;
        let text = std::str::from_utf8(&bytes).map_err(|e| refuse(format!("not UTF-8 text: {e}")))?;
        let setup = RetargetSetup::from_ron_str(text).map_err(|e| refuse(e.to_string()))?;
        Ok(Self {
            path: path.to_string(),
            setup,
            hash: *blake3::hash(&bytes).as_bytes(),
        })
    }

    /// Pairs `source` with `target` under this setup. The setup decides the pairs; a non-empty
    /// `bone_map` beside it must name the same ones (source joint to target joint), so an import
    /// never bakes a map that differs from the one its settings show.
    ///
    /// # Errors
    ///
    /// [`BvhError::Retarget`] naming the path when the setup does not fit either skeleton or
    /// `bone_map` pairs a joint differently.
    pub fn retargeter(
        &self,
        source: &Skeleton,
        target: &Skeleton,
        bone_map: &BTreeMap<String, String>,
    ) -> Result<Retargeter, BvhError> {
        let refuse = |why: String| BvhError::Retarget(format!("setup {:?}: {why}", self.path));
        let retargeter = self
            .setup
            .build(source, target)
            .map_err(|e| refuse(e.to_string()))?;
        if bone_map.is_empty() {
            return Ok(retargeter);
        }
        let profile = |side: &regia_animation::retarget_setup::RigRoles, skeleton| {
            side.profile_for(skeleton).map_err(|e| refuse(e.to_string()))
        };
        let source_roles = profile(&self.setup.source, source)?.roles;
        let target_roles = profile(&self.setup.target, target)?.roles;
        let pairs: Vec<(&String, &String)> = source_roles
            .iter()
            .filter_map(|(role, joint)| Some((joint, target_roles.get(role)?)))
            .collect();
        let fix = "write the map again from the saved setup, or clear bone_map";
        for (from, to) in bone_map {
            if !pairs.contains(&(from, to)) {
                return Err(refuse(format!(
                    "bone_map pairs {from:?} with {to:?}, which the setup does not; {fix}"
                )));
            }
        }
        for (from, to) in pairs {
            if bone_map.get(from) != Some(to) {
                return Err(refuse(format!(
                    "it pairs {from:?} with {to:?}, which bone_map does not; {fix}"
                )));
            }
        }
        Ok(retargeter)
    }
}

/// Retargets `import`'s clip to `target` under a saved setup: rest offsets, skipped roles, scales and
/// IK goals included, as the runtime [`Retargeter`] applies them ([`SetupFile::retargeter`]).
///
/// # Errors
///
/// [`SetupFile::retargeter`]'s.
pub fn retarget_import_with_setup(
    import: &BvhImport,
    target: &Skeleton,
    setup: &SetupFile,
    bone_map: &BTreeMap<String, String>,
) -> Result<AnimationClip, BvhError> {
    let mut clip = setup
        .retargeter(&import.skeleton, target, bone_map)?
        .retarget_clip(&import.clip);
    clip.name = import.clip.name.clone();
    Ok(clip)
}

/// The project files the cook of the BVH source `rel_path` reads for its retarget: the target and the
/// setup. Empty without a readable `.meta` or a retarget; never creates the `.meta`.
pub(crate) fn retarget_inputs(source: &Path, rel_path: &str, project_root: &Path) -> Vec<PathBuf> {
    let Some(meta) = std::fs::read(regia_asset::meta_path_for(source))
        .ok()
        .and_then(|bytes| regia_asset::MetaSidecar::from_ron(&bytes).ok())
    else {
        return Vec::new();
    };
    let settings =
        crate::import_rules::resolve_for_cook(project_root, rel_path, "bvh", meta.settings.as_deref());
    let Some(retarget) = BvhImportSettings::try_from_meta_string(Some(settings.as_ref()))
        .ok()
        .and_then(|s| s.retarget)
    else {
        return Vec::new();
    };
    std::iter::once(&retarget.target)
        .chain(&retarget.setup)
        .filter_map(|rel| crate::cook::join_bounded(project_root, rel, Some(project_root)).ok())
        .map(|path| crate::cook::lexically_clean(&path))
        .collect()
}
