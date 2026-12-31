// SPDX-License-Identifier: MPL-2.0
//! The retarget of a BVH import with a chosen solver: reading the target skeleton, building the
//! retargeter from the setup or the bone map, and the bake with the quality of both solvers.

use std::collections::BTreeMap;
use std::path::Path;

use regia_animation::retarget::{RetargetOptions, RetargetProfile, Retargeter};
use regia_animation::{AnimationClip, RetargetSolver, Skeleton, SolverComparison};

use super::{BvhError, BvhImport, BvhRetarget, SetupFile};
use crate::gltf_anim::{GltfAnimSettings, import_gltf_animation_with_base};

/// What a caller chooses over the saved setup's own values (`None`: the setup's, or the default
/// without a setup).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SolverChoice {
    /// How the target pose is solved.
    pub solver: Option<RetargetSolver>,
    /// Whether planted feet are held.
    pub foot_plant: Option<bool>,
}

/// A retarget baked by [`bake_with_solver`].
#[derive(Clone, Debug)]
pub struct SolverBake {
    /// The target skeleton the clip plays on.
    pub skeleton: Skeleton,
    /// The baked clip, under the import's clip name.
    pub clip: AnimationClip,
    /// The solver that baked it.
    pub solver: RetargetSolver,
    /// Whether planted feet were held.
    pub foot_plant: bool,
    /// Both solvers' quality on the import's clip.
    pub comparison: SolverComparison,
}

/// Reads the skeleton of the skin `retarget` names, with the blake3 of the target file's bytes.
///
/// # Errors
///
/// [`BvhError::Retarget`] naming the target when it leaves the project, cannot be read, or has no
/// such skin.
pub fn read_target(project_root: &Path, retarget: &BvhRetarget) -> Result<(Skeleton, [u8; 32]), BvhError> {
    let refuse = |why: String| BvhError::Retarget(format!("target {:?}: {why}", retarget.target));
    // The target is a project file (ADR-5869): an absolute path or a `..` out of the project would
    // read any host glTF.
    let path =
        crate::cook::join_bounded(project_root, &retarget.target, Some(project_root)).map_err(refuse)?;
    let bytes = std::fs::read(&path)
        .map_err(|e| BvhError::Retarget(format!("cannot read target {:?}: {e}", retarget.target)))?;
    let anim = import_gltf_animation_with_base(&bytes, path.parent(), &GltfAnimSettings::default())
        .map_err(|e| refuse(e.to_string()))?;
    let skin = anim.skins.into_iter().nth(retarget.skin).ok_or_else(|| {
        BvhError::Retarget(format!(
            "target {:?} has no skin {}",
            retarget.target, retarget.skin
        ))
    })?;
    Ok((skin.skeleton, *blake3::hash(&bytes).as_bytes()))
}

/// The retargeter of an import: under `setup` when there is one, otherwise from `bone_map` (source
/// joint to target joint), otherwise from roles guessed from joint names; `choice` goes over both.
///
/// # Errors
///
/// [`BvhError::Retarget`] when a mapped joint is missing, no roles pair, or the setup does not fit.
pub fn import_retargeter(
    source: &Skeleton,
    target: &Skeleton,
    bone_map: &BTreeMap<String, String>,
    setup: Option<&SetupFile>,
    choice: SolverChoice,
) -> Result<Retargeter, BvhError> {
    if let Some(file) = setup {
        let mut file = file.clone();
        file.setup.solver = choice.solver.unwrap_or(file.setup.solver);
        file.setup.foot_plant = choice.foot_plant.unwrap_or(file.setup.foot_plant);
        return file.retargeter(source, target, bone_map);
    }
    let (source_profile, target_profile) = if bone_map.is_empty() {
        (
            RetargetProfile::guess_humanoid(source),
            RetargetProfile::guess_humanoid(target),
        )
    } else {
        let mut sp = RetargetProfile::default();
        let mut tp = RetargetProfile::default();
        for (src, tgt) in bone_map {
            sp = sp.with(tgt.clone(), src.clone());
            tp = tp.with(tgt.clone(), tgt.clone());
        }
        (sp, tp)
    };
    let defaults = RetargetOptions::default();
    let options = RetargetOptions {
        solver: choice.solver.unwrap_or(defaults.solver),
        foot_plant: choice.foot_plant.unwrap_or(defaults.foot_plant),
        ..defaults
    };
    Retargeter::with_options(source, &source_profile, target, &target_profile, &options)
        .map_err(|e| BvhError::Retarget(e.to_string()))
}

/// Bakes `import` onto the target `retarget` names, as the cook does, with `choice` over the saved
/// setup, and measures both solvers on the same clip.
///
/// # Errors
///
/// As [`read_target`], [`SetupFile::read`] and [`import_retargeter`].
pub fn bake_with_solver(
    project_root: &Path,
    import: &BvhImport,
    retarget: &BvhRetarget,
    choice: SolverChoice,
) -> Result<SolverBake, BvhError> {
    let (skeleton, _) = read_target(project_root, retarget)?;
    let setup = retarget
        .setup
        .as_deref()
        .map(|path| SetupFile::read(project_root, path))
        .transpose()?;
    let retargeter = import_retargeter(
        &import.skeleton,
        &skeleton,
        &retarget.bone_map,
        setup.as_ref(),
        choice,
    )?;
    let mut clip = retargeter.retarget_clip(&import.clip);
    clip.name = import.clip.name.clone();
    Ok(SolverBake {
        clip,
        solver: retargeter.solver(),
        foot_plant: retargeter.foot_plant(),
        comparison: retargeter.compare_solvers(&import.clip),
        skeleton,
    })
}
