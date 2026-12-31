// SPDX-License-Identifier: MPL-2.0
//! How an authored drone model binds to a multirotor (ADR-16992, `book/agents/film-contracts.md`).
//!
//! Binding reads imported glTF node names and clip names only; it adds no file format and no
//! cooked field:
//!
//! - rotor nodes `rotor_0` to `rotor_{n-1}`, in the order of [`MultirotorConfig::rotors`], turn
//!   about their local +Y with the sign of that rotor's [`SpinDirection`];
//! - the optional clips [`FOLDED_CLIP`] and [`DEPLOYED_CLIP`] pose the arms;
//! - level-of-detail nodes use the importer's `<stem>_LOD<n>` suffix ([`parse_lod_name`]).
//!
//! `rig_model::attach_drone_rig` (feature `client`) builds the drawable entities from a binding.
//! The procedural model of `model::spawn_playable_drone` stays the default.

use std::sync::Arc;

use regia_animation::AnimationClip;
use regia_app::prelude::*;
use regia_asset::parse_lod_name;
use regia_core::math::Mat4;
use regia_physics::multirotor::{MultirotorConfig, SpinDirection};
use regia_scene::Transform;

/// Name prefix of a rotor node. The rest of the name is the rotor index in decimal.
pub const ROTOR_NODE_PREFIX: &str = "rotor_";
/// Clip that poses the arms folded for storage.
pub const FOLDED_CLIP: &str = "folded";
/// Clip that poses the arms ready to fly.
pub const DEPLOYED_CLIP: &str = "deployed";

/// Why an authored model does not bind to a multirotor. Every variant names the node or clip.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DroneRigError {
    /// A rotor of the configuration has no node.
    #[error("node `{node}` is missing: the multirotor has {expected} rotors")]
    MissingRotor {
        /// The expected node name.
        node: String,
        /// Rotors in the configuration.
        expected: usize,
    },
    /// A rotor node has no rotor in the configuration.
    #[error("node `{node}` is extra: the multirotor has {expected} rotors, numbered from 0")]
    ExtraRotor {
        /// The node name in the model.
        node: String,
        /// Rotors in the configuration.
        expected: usize,
    },
    /// Two nodes claim one rotor at one level of detail.
    #[error("node `{node}` repeats a rotor that another node already binds")]
    DuplicateRotor {
        /// The second node's name.
        node: String,
    },
    /// A rotor index has a leading zero or does not fit.
    #[error("node `{node}`: write the rotor index in decimal without leading zeros")]
    BadRotorName {
        /// The node name in the model.
        node: String,
    },
    /// A node's matrix is not a translation, rotation and scale, or a rotor node is mirrored.
    #[error("node `{node}`: {reason}")]
    NodeTransform {
        /// The node name in the model.
        node: String,
        /// What is wrong with the matrix.
        reason: &'static str,
    },
    /// A mesh cannot follow its node.
    #[error("node `{node}`: {reason}")]
    NodeMesh {
        /// The node name in the model.
        node: String,
        /// What is wrong with the mesh.
        reason: &'static str,
    },
    /// An arm clip cannot pose the model.
    #[error("clip `{clip}`: {reason}")]
    ArmClip {
        /// The clip name.
        clip: String,
        /// What is wrong, with the node name when one node is at fault.
        reason: String,
    },
    /// The entity is not a multirotor, or not an attached rig.
    #[error("entity {entity} is not {expected}")]
    WrongEntity {
        /// The entity.
        entity: Entity,
        /// What the call needs.
        expected: &'static str,
    },
}

impl DroneRigError {
    /// Stable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MissingRotor { .. } => "drone_rig_missing_rotor",
            Self::ExtraRotor { .. } => "drone_rig_extra_rotor",
            Self::DuplicateRotor { .. } => "drone_rig_duplicate_rotor",
            Self::BadRotorName { .. } => "drone_rig_bad_rotor_name",
            Self::NodeTransform { .. } => "drone_rig_node_transform",
            Self::NodeMesh { .. } => "drone_rig_node_mesh",
            Self::ArmClip { .. } => "drone_rig_arm_clip",
            Self::WrongEntity { .. } => "drone_rig_wrong_entity",
        }
    }
}

/// The node of one rotor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DroneRotorNode {
    /// Index into the node list given to [`bind_drone_rotors`]: the rotor's most detailed node.
    pub node: usize,
    /// Direction the rotor turns about the node's local +Y: counter-clockwise seen from above is
    /// a positive angle.
    pub spin: SpinDirection,
}

/// The rotor index and level of detail in a node name: `rotor_2` is `(2, 0)`, `rotor_2_LOD1` is
/// `(2, 1)`. `Ok(None)` for a name that is not a rotor name (`rotor_guard`, `Rotor_0`).
///
/// # Errors
///
/// [`DroneRigError::BadRotorName`] when the index has a leading zero or does not fit in `usize`.
pub fn parse_rotor_node_name(name: &str) -> Result<Option<(usize, u32)>, DroneRigError> {
    let (stem, lod) = parse_lod_name(name).unwrap_or((name, 0));
    let Some(digits) = stem.strip_prefix(ROTOR_NODE_PREFIX) else {
        return Ok(None);
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let bad = || DroneRigError::BadRotorName {
        node: name.to_owned(),
    };
    if digits.len() > 1 && digits.starts_with('0') {
        return Err(bad());
    }
    digits.parse().map(|index| Some((index, lod))).map_err(|_| bad())
}

/// Finds the node of every rotor of `config` by name, in rotor order.
///
/// A rotor needs its LOD 0 node (`rotor_<i>` or `rotor_<i>_LOD0`); coarser levels are optional.
///
/// # Errors
///
/// The naming variants of [`DroneRigError`]. A misnumbered model reports the node it has too many
/// before the one it lacks, because that is the node to rename.
pub fn bind_drone_rotors(
    node_names: &[&str],
    config: &MultirotorConfig,
) -> Result<Vec<DroneRotorNode>, DroneRigError> {
    let expected = config.rotors.len();
    let mut found: Vec<Vec<(u32, usize)>> = vec![Vec::new(); expected];
    for (node, name) in node_names.iter().enumerate() {
        let Some((index, lod)) = parse_rotor_node_name(name)? else {
            continue;
        };
        let Some(levels) = found.get_mut(index) else {
            return Err(DroneRigError::ExtraRotor {
                node: (*name).to_owned(),
                expected,
            });
        };
        if levels.iter().any(|(level, _)| *level == lod) {
            return Err(DroneRigError::DuplicateRotor {
                node: (*name).to_owned(),
            });
        }
        levels.push((lod, node));
    }
    config
        .rotors
        .iter()
        .zip(&found)
        .enumerate()
        .map(|(index, (rotor, levels))| {
            levels
                .iter()
                .find(|(lod, _)| *lod == 0)
                .map(|&(_, node)| DroneRotorNode {
                    node,
                    spin: rotor.spin,
                })
                .ok_or_else(|| DroneRigError::MissingRotor {
                    node: format!("{ROTOR_NODE_PREFIX}{index}"),
                    expected,
                })
        })
        .collect()
}

/// Which way the arms are posed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DroneArmState {
    /// Ready to fly. Without a [`DEPLOYED_CLIP`] this is the model's bind pose.
    #[default]
    Deployed,
    /// Folded for storage. Without a [`FOLDED_CLIP`] the model cannot fold.
    Folded,
}

impl DroneArmState {
    /// The clip that poses this state.
    #[must_use]
    pub const fn clip_name(self) -> &'static str {
        match self {
            Self::Deployed => DEPLOYED_CLIP,
            Self::Folded => FOLDED_CLIP,
        }
    }
}

/// The arm clips a model has. Both are optional.
#[derive(Clone, Debug, Default)]
pub struct DroneArmClips {
    deployed: Option<Arc<AnimationClip>>,
    folded: Option<Arc<AnimationClip>>,
}

impl DroneArmClips {
    /// Picks the clips named exactly [`DEPLOYED_CLIP`] and [`FOLDED_CLIP`] and checks that they
    /// can pose a model with these node names. Other clips are ignored.
    ///
    /// # Errors
    ///
    /// [`DroneRigError::ArmClip`]: the name is used twice, the clip animates no plain node, or an
    /// animated node is absent from the model or shares its name with another node.
    pub fn from_clips(clips: &[AnimationClip], node_names: &[&str]) -> Result<Self, DroneRigError> {
        let pick = |state: DroneArmState| -> Result<Option<Arc<AnimationClip>>, DroneRigError> {
            let name = state.clip_name();
            let fail = |reason: String| DroneRigError::ArmClip {
                clip: name.to_owned(),
                reason,
            };
            let mut named = clips.iter().filter(|clip| clip.name == name);
            let Some(clip) = named.next() else {
                return Ok(None);
            };
            if named.next().is_some() {
                return Err(fail("the model has two clips of this name".to_owned()));
            }
            let Some(animation) = &clip.node_animation else {
                return Err(fail("it animates no node".to_owned()));
            };
            animation.validate().map_err(fail)?;
            for track in animation.nodes.iter().filter(|track| track.animated()) {
                let name = track.node.name.as_str();
                match node_names.iter().filter(|node| **node == name).count() {
                    1 => {}
                    0 => return Err(fail(format!("the model has no node `{name}`"))),
                    _ => return Err(fail(format!("several nodes are named `{name}`"))),
                }
            }
            Ok(Some(Arc::new(clip.clone())))
        };
        Ok(Self {
            deployed: pick(DroneArmState::Deployed)?,
            folded: pick(DroneArmState::Folded)?,
        })
    }

    /// The clip of `state`, if the model has one.
    #[must_use]
    pub fn get(&self, state: DroneArmState) -> Option<&AnimationClip> {
        match state {
            DroneArmState::Deployed => self.deployed.as_deref(),
            DroneArmState::Folded => self.folded.as_deref(),
        }
    }
}

/// An attached authored model, on the entity that carries [`super::DroneVisualModel`].
#[derive(Component, Clone, Debug)]
pub struct DroneRig {
    /// Entity of every model node, in node order. A rotor's entity is its mount: the blades turn
    /// on a child of it, so an arm clip may move the mount while the rotor runs.
    pub nodes: Vec<Entity>,
    pub(super) names: Vec<String>,
    pub(super) bind: Vec<Transform>,
    pub(super) clips: DroneArmClips,
    pub(super) state: DroneArmState,
}

impl DroneRig {
    /// The state last posed by [`pose_drone_arms`]; [`DroneArmState::Deployed`] at attach.
    #[must_use]
    pub const fn arm_state(&self) -> DroneArmState {
        self.state
    }

    /// The model's arm clips.
    #[must_use]
    pub const fn arm_clips(&self) -> &DroneArmClips {
        &self.clips
    }
}

/// Poses the arms of the rig on `model` at `progress` (`0.0` to `1.0`, clamped) through the clip
/// of `state`; `1.0` is the clip's last key, the settled pose. Nodes the clip does not animate go
/// to the bind pose.
///
/// Returns whether the model now shows `state`. Without a `deployed` clip the bind pose counts as
/// deployed. Without a `folded` clip nothing moves, the state is kept and the result is `false`.
///
/// # Errors
///
/// [`DroneRigError::WrongEntity`] when `model` has no [`DroneRig`], and
/// [`DroneRigError::ArmClip`] or [`DroneRigError::NodeTransform`] when the clip samples to a
/// matrix that is not a translation, rotation and scale. Nothing moves on an error.
pub fn pose_drone_arms(
    world: &mut World,
    model: Entity,
    state: DroneArmState,
    progress: f32,
) -> Result<bool, DroneRigError> {
    let Some(rig) = world.get::<DroneRig>(model) else {
        return Err(DroneRigError::WrongEntity {
            entity: model,
            expected: "an attached drone rig",
        });
    };
    let mut pose = rig.bind.clone();
    match rig.clips.get(state).and_then(|clip| clip.node_animation.as_ref()) {
        Some(animation) => {
            let progress = if progress.is_finite() {
                progress.clamp(0.0, 1.0)
            } else {
                1.0
            };
            let mut samples = Vec::with_capacity(animation.nodes.len());
            animation
                .sample((animation.end - animation.start) * progress, &mut samples)
                .map_err(|reason| DroneRigError::ArmClip {
                    clip: state.clip_name().to_owned(),
                    reason,
                })?;
            for (track, sample) in animation.nodes.iter().zip(&samples) {
                if !track.animated() {
                    continue;
                }
                // A scene root's cooked transform includes the importer's axis turn and scale,
                // which the sampler puts in `world` only.
                let local = if track.parent.is_some() {
                    sample.local
                } else {
                    sample.world
                };
                if let Some(slot) = rig.names.iter().position(|name| *name == track.node.name) {
                    pose[slot] = node_transform(&track.node.name, local)?;
                }
            }
        }
        None if state == DroneArmState::Folded => return Ok(false),
        None => {}
    }
    let nodes = rig.nodes.clone();
    for (entity, transform) in nodes.into_iter().zip(pose) {
        if let Some(mut current) = world.get_mut::<Transform>(entity) {
            *current = transform;
        }
    }
    if let Some(mut rig) = world.get_mut::<DroneRig>(model) {
        rig.state = state;
    }
    Ok(true)
}

/// `matrix` as a [`Transform`], or the node's error when translation, rotation and scale do not
/// reproduce it (shear, a zero scale or a non-finite value).
pub(super) fn node_transform(node: &str, matrix: Mat4) -> Result<Transform, DroneRigError> {
    let fail = || DroneRigError::NodeTransform {
        node: node.to_owned(),
        reason: "its matrix is not a translation, rotation and non-zero scale",
    };
    let determinant = matrix.determinant();
    if !matrix.is_finite() || !determinant.is_finite() || determinant == 0.0 {
        return Err(fail());
    }
    let (scale, rotation, translation) = matrix.to_scale_rotation_translation();
    let rebuilt = Mat4::from_scale_rotation_translation(scale, rotation, translation);
    let tolerance = 1.0e-4 * scale.abs().max_element().max(1.0e-6);
    let axes = |m: Mat4| [m.x_axis, m.y_axis, m.z_axis];
    let matches = axes(rebuilt)
        .into_iter()
        .zip(axes(matrix))
        .all(|(a, b)| (a - b).abs().max_element() <= tolerance);
    if !matches {
        return Err(fail());
    }
    Ok(Transform {
        translation,
        rotation,
        scale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::{Quat, Vec3, Vec4};

    #[test]
    fn rotor_names_carry_an_index_and_a_level() {
        assert_eq!(parse_rotor_node_name("rotor_0"), Ok(Some((0, 0))));
        assert_eq!(parse_rotor_node_name("rotor_3_LOD0"), Ok(Some((3, 0))));
        assert_eq!(parse_rotor_node_name("rotor_7_LOD2"), Ok(Some((7, 2))));
        for other in [
            "rotor_guard",
            "rotor_",
            "Rotor_0",
            "rotor0",
            "arm_0",
            "rotor_0_cap",
        ] {
            assert_eq!(parse_rotor_node_name(other), Ok(None), "{other}");
        }
        for bad in ["rotor_00", "rotor_99999999999999999999999"] {
            let err = parse_rotor_node_name(bad).expect_err(bad);
            assert_eq!(err.code(), "drone_rig_bad_rotor_name");
            assert!(err.to_string().contains(bad));
        }
    }

    #[test]
    fn rotors_bind_in_config_order_whatever_the_node_order() {
        let names = [
            "hull",
            "rotor_3",
            "rotor_1_LOD1",
            "rotor_1_LOD0",
            "rotor_0",
            "rotor_2",
        ];
        let config = MultirotorConfig::quad_x();
        let bound = bind_drone_rotors(&names, &config).expect("bind");
        assert_eq!(bound.iter().map(|r| r.node).collect::<Vec<_>>(), [4, 3, 5, 1]);
        for (rotor, node) in config.rotors.iter().zip(&bound) {
            assert_eq!(rotor.spin, node.spin);
        }
    }

    #[test]
    fn every_naming_error_names_the_node() {
        let config = MultirotorConfig::quad_x();
        for (names, code, node) in [
            (
                vec!["rotor_0", "rotor_1", "rotor_2"],
                "drone_rig_missing_rotor",
                "`rotor_3`",
            ),
            (
                vec!["rotor_0", "rotor_1", "rotor_2", "rotor_3_LOD1"],
                "drone_rig_missing_rotor",
                "`rotor_3`",
            ),
            (
                vec!["rotor_0", "rotor_1", "rotor_2", "rotor_3", "rotor_4"],
                "drone_rig_extra_rotor",
                "`rotor_4`",
            ),
            (
                vec!["rotor_0", "rotor_1", "rotor_2", "rotor_3", "rotor_1_LOD0"],
                "drone_rig_duplicate_rotor",
                "`rotor_1_LOD0`",
            ),
        ] {
            let err = bind_drone_rotors(&names, &config).expect_err("must not bind");
            assert_eq!(err.code(), code, "{names:?}");
            assert!(err.to_string().contains(node), "{err}");
        }
    }

    #[test]
    fn node_transforms_refuse_shear_and_zero_scale() {
        let trs = Mat4::from_scale_rotation_translation(
            Vec3::new(1.0, 2.0, 0.5),
            Quat::from_xyzw(0.0, 0.6, 0.0, 0.8),
            Vec3::new(3.0, 4.0, 5.0),
        );
        let transform = node_transform("arm", trs).expect("plain transform");
        assert!((transform.translation - Vec3::new(3.0, 4.0, 5.0)).length() < 1.0e-5);
        let mut shear = Mat4::IDENTITY;
        shear.y_axis = Vec4::new(0.5, 1.0, 0.0, 0.0);
        for bad in [shear, Mat4::from_scale(Vec3::new(1.0, 0.0, 1.0))] {
            let err = node_transform("arm", bad).expect_err("refused");
            assert_eq!(err.code(), "drone_rig_node_transform");
            assert!(err.to_string().contains("`arm`"));
        }
    }
}
