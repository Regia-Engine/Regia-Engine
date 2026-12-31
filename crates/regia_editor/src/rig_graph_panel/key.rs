// SPDX-License-Identifier: MPL-2.0
//! Keying the Rig Graph's working pose into a clip of the preview rig (spec 104 § 7, ANI-05).
//!
//! The pose the viewport controls produced is written as joint keys at one time on one clip,
//! through the animation tools' own key writer (`regia_animation::anim_tools::key_joint`) and the
//! same clip-swap undo step the tween uses ([`crate::anim::viewport_tools::ClipKeyEdit`]): one
//! entry on the shared undo stack per call, and the Clip panel, the motion trails and the Anim
//! Graph preview read the keyed clip at once. The working pose and the document are untouched.
//!
//! Which clip and time: the ones given, else the clip and time the working pose was seeded from
//! (`PresetSource::Clip`), else the Clip panel's clip and playhead. Which joints: by default each
//! joint whose working-pose transform differs from the clip sampled at that time over the bind
//! pose; or the joints of named controls (an FK control's joint, an IK control's chain); or every
//! joint.
//!
//! Joint keys live in the editor session's preview rig, as the tween's do: the clip's source file
//! is not rewritten.

use std::sync::Arc;

use regia_animation::anim_tools::{TweenKeys, check_key_time, key_joint};
use regia_animation::pose::Pose;
use regia_animation::rig_graph::PresetSource;
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_ecs::prelude::*;

use super::{RigGraphEditor, RigPanelError, not_open};
use crate::anim::AnimEditor;
use crate::anim::viewport_tools::{ClipKeyEdit, control_joints, rig_clip};
use crate::command::{EditorCommand, UndoStack};

/// Which joints [`key_pose`] keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum KeyJoints {
    /// Each joint whose working-pose transform differs from the clip at the key time.
    #[default]
    Changed,
    /// Every joint of the rig.
    All,
    /// The joints the named controls drive (a Rig Graph control's joint or chain, or a joint name).
    Controls(Vec<String>),
}

/// What [`key_pose`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyPoseReport {
    /// The clip keyed.
    pub clip: String,
    /// The key time, seconds.
    pub time: f32,
    /// The keys written, one entry per joint that gained at least one key, in joint order.
    pub keys: Vec<TweenKeys>,
    /// Whether an undo entry was pushed (`false` when every chosen joint already matched).
    pub pushed: bool,
}

fn same_rotation(a: regia_core::math::Quat, b: regia_core::math::Quat) -> bool {
    let bits = |q: regia_core::math::Quat| q.to_array().map(f32::to_bits);
    bits(a) == bits(b) || bits(a) == bits(-b)
}

fn same_vec3(a: regia_core::math::Vec3, b: regia_core::math::Vec3) -> bool {
    a.to_array().map(f32::to_bits) == b.to_array().map(f32::to_bits)
}

/// The joints whose transform in `pose` differs from `sampled`, in joint order.
fn changed_joints(pose: &Pose, sampled: &Pose) -> Vec<u32> {
    (0..pose.len().min(sampled.len()))
        .filter(|&j| {
            !(same_vec3(pose.translations[j], sampled.translations[j])
                && same_rotation(pose.rotations[j], sampled.rotations[j])
                && same_vec3(pose.scales[j], sampled.scales[j]))
        })
        .map(|j| j as u32)
        .collect()
}

/// Whether two skeletons are the same rig: the same joints in the same order under the same
/// parents.
fn same_rig(a: &Skeleton, b: &Skeleton) -> bool {
    a.joint_names == b.joint_names && a.parents == b.parents
}

/// Keys the working pose into clip `clip` of the preview rig at `time` (defaults in the module
/// docs). One undo entry when any key is written; nothing changes when every chosen joint already
/// matches the clip there.
///
/// # Errors
///
/// `rig_not_open`; `no_rig` when no preview rig is loaded in the Animation editor (its clips are
/// the ones keyed); `bad_setting` (no clip, a time outside the clip, an empty control list);
/// `unknown_clip`; `rig_mismatch` when the open document was compiled against another rig than
/// the preview rig; `unknown_control`. Nothing changes on an error.
pub fn key_pose(
    world: &mut World,
    clip: Option<&str>,
    time: Option<f32>,
    joints: KeyJoints,
) -> Result<KeyPoseReport, RigPanelError> {
    let _span = tracing::info_span!("riggraph_key_pose").entered();
    let (skeleton, pose, source) = {
        let editor = world.get_resource::<RigGraphEditor>().ok_or_else(not_open)?;
        if !editor.is_open() {
            return Err(not_open());
        }
        let skeleton = editor.skeleton.clone().ok_or_else(not_open)?;
        (skeleton, editor.pose.clone(), editor.source.clone())
    };
    let seeded = match source {
        Some(PresetSource::Clip { clip, time }) => Some((clip, time)),
        _ => None,
    };
    let name = clip
        .map(str::to_string)
        .or_else(|| seeded.as_ref().map(|(c, _)| c.clone()));
    let time = time
        .or_else(|| {
            seeded
                .as_ref()
                .filter(|(c, _)| name.as_deref().is_none_or(|n| n == c))
                .map(|(_, t)| *t)
        })
        .or_else(|| world.get_resource::<AnimEditor>().map(|e| e.ui.scrub))
        .unwrap_or(0.0);
    let (_, rig_source, rig_skeleton, before) =
        rig_clip(world, name.as_deref()).map_err(|e| RigPanelError::new(e.code, e.message))?;
    if !(Arc::ptr_eq(&skeleton, &rig_skeleton) || same_rig(&skeleton, &rig_skeleton)) {
        return Err(RigPanelError::new(
            "rig_mismatch",
            "the Rig Graph document is posed on another rig than the Animation editor's preview rig: \
             reopen it with the preview rig loaded",
        ));
    }
    if pose.len() != skeleton.len() {
        return Err(not_open());
    }
    check_key_time(time, before.duration).map_err(|e| RigPanelError::new(e.code, e.message))?;
    let chosen: Vec<u32> = match joints {
        KeyJoints::Changed => {
            let mut sampled = skeleton.bind_pose_pose();
            before.sample_pose(time, &mut sampled);
            changed_joints(&pose, &sampled)
        }
        KeyJoints::All => (0..skeleton.len() as u32).collect(),
        KeyJoints::Controls(names) => {
            if names.is_empty() {
                return Err(RigPanelError::new(
                    "bad_setting",
                    "`controls` is empty: name at least one control",
                ));
            }
            let mut out: Vec<u32> = Vec::new();
            for name in &names {
                for j in control_joints(world, &skeleton, name)
                    .map_err(|e| RigPanelError::new(e.code, e.message))?
                {
                    if !out.contains(&j) {
                        out.push(j);
                    }
                }
            }
            out.sort_unstable();
            out
        }
    };
    let mut after = (*before).clone();
    let mut keys = Vec::new();
    for joint in chosen {
        let j = joint as usize;
        let (Some(bind), Some(&translation), Some(&rotation), Some(&scale)) = (
            skeleton.bind_pose.get(j),
            pose.translations.get(j),
            pose.rotations.get(j),
            pose.scales.get(j),
        ) else {
            continue;
        };
        let value = LocalBind {
            translation,
            rotation,
            scale,
        };
        let written = key_joint(&mut after, joint, time, &value, bind)
            .map_err(|e| RigPanelError::new(e.code, e.message))?;
        if written.any() {
            keys.push(written);
        }
    }
    let clip_name = before.name.clone();
    if keys.is_empty() {
        return Ok(KeyPoseReport {
            clip: clip_name,
            time,
            keys,
            pushed: false,
        });
    }
    let mut command = ClipKeyEdit::new(
        format!("key pose on {clip_name} at {time} s"),
        rig_source,
        clip_name.clone(),
        before,
        Arc::new(after),
    );
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
    Ok(KeyPoseReport {
        clip: clip_name,
        time,
        keys,
        pushed: true,
    })
}
