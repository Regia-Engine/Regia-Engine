// SPDX-License-Identifier: MPL-2.0
//! Crowd motion trees as data: `.motiontree.ron` v1 (registry `crowd-motion-tree`, `docs/formats/crowds.md` § 3).
//!
//! A motion tree names the states a crowd agent can play, the transitions between them, the additive layers
//! above them and how the pose adapts to slopes. This module holds the file types, the checks and the
//! canonical writer. It does not play a tree. Clip names are resolved against an archetype when the tree is
//! bound to one, so a missing clip is not an error here.

use std::collections::BTreeSet;

use regia_asset::authored::{AuthoredError, AuthoredFormat};
use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes};
use serde::{Deserialize, Serialize};

/// The registry name of the format.
pub const CROWD_MOTION_FORMAT: &str = "crowd-motion-tree";
/// The `.motiontree.ron` version this build reads and writes.
pub const CROWD_MOTION_FORMAT_VERSION: u32 = 1;
/// The file suffix.
pub const CROWD_MOTION_SUFFIX: &str = ".motiontree.ron";

/// Most states in a tree.
pub const MAX_MOTION_STATES: usize = 64;
/// Most transitions in a tree.
pub const MAX_MOTION_TRANSITIONS: usize = 256;
/// Most additive layers in a tree.
pub const MAX_ADDITIVE_LAYERS: usize = 16;
/// Most clip variants in one action state.
pub const MAX_ACTION_VARIANTS: usize = 16;
/// Most clips with sync markers, and the most markers on one clip.
pub const MAX_SYNC_MARKERS: usize = 64;
/// Most mask roots on one layer.
pub const MAX_MASK_ROOTS: usize = 256;
/// Additive weight slots an agent has.
pub const ADDITIVE_SLOTS: u8 = 4;

const FORMAT: AuthoredFormat = AuthoredFormat {
    name: CROWD_MOTION_FORMAT,
    version: CROWD_MOTION_FORMAT_VERSION,
    max_bytes: 1 << 20,
    version_code: "crowd_motion_version",
    parse_code: "crowd_motion_parse",
    invalid_code: "crowd_motion_invalid",
};

/// A `.motiontree.ron` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrowdMotionTreeDef {
    /// [`CROWD_MOTION_FORMAT_VERSION`].
    pub format_version: u32,
    /// The tree's name.
    pub name: String,
    /// The state an agent starts in.
    #[serde(default = "default_state")]
    pub default_state: String,
    /// Slope adaptation.
    #[serde(default)]
    pub terrain: TerrainAdaptDef,
    /// Named sync markers per clip.
    #[serde(default)]
    pub sync_markers: Vec<ClipSyncMarkersDef>,
    /// The states, with unique names.
    pub states: Vec<MotionStateDef>,
    /// The transitions. A pair of states appears once.
    #[serde(default)]
    pub transitions: Vec<MotionTransitionDef>,
    /// Layers above the state's pose, with unique names.
    #[serde(default)]
    pub additive_layers: Vec<AdditiveLayerDef>,
}

/// How the pose adapts to a slope.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerrainAdaptDef {
    /// Whether the pose adapts at all.
    pub enabled: bool,
    /// Largest body lean in degrees, in `[0, 45]`.
    pub max_slope_lean_deg: f32,
    /// Share of the lean the spine takes back, in `[0, 1]`.
    pub counter_lean_scale: f32,
    /// Distance between the feet in meters, in `[0, 2]`.
    pub stance_span_m: f32,
    /// Largest pelvis drop in meters, in `[0, 1]`.
    pub max_pelvis_drop_m: f32,
    /// Smoothing rate of the slope in Hz, above 0 and at most 120.
    pub slope_smooth_hz: f32,
}

impl Default for TerrainAdaptDef {
    fn default() -> Self {
        Self {
            enabled: true,
            max_slope_lean_deg: 20.0,
            counter_lean_scale: 0.5,
            stance_span_m: 0.45,
            max_pelvis_drop_m: 0.25,
            slope_smooth_hz: 10.0,
        }
    }
}

/// The sync markers of one clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipSyncMarkersDef {
    /// The clip's name in the archetype.
    pub clip: String,
    /// The markers. A loaded file has them sorted by phase, and no two share a phase.
    pub markers: Vec<MotionSyncMarkerDef>,
}

/// One marker on a clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionSyncMarkerDef {
    /// The marker's name, such as `left_foot`. A clip can repeat a name.
    pub name: String,
    /// The position in the clip, in `[0, 1)`.
    pub phase: f32,
}

/// One state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionStateDef {
    /// Unique name; a brain's action selects a state by it.
    pub name: String,
    /// What the state plays.
    pub kind: MotionStateKind,
    /// Whether feet may lock to the ground.
    #[serde(default = "yes")]
    pub allow_foot_lock: bool,
    /// Whether the body follows the ground.
    #[serde(default)]
    pub ground_pin: GroundPinMode,
}

/// What a state plays.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum MotionStateKind {
    /// The archetype's gaits, blended by speed.
    Locomotion,
    /// One clip out of a weighted set.
    Action {
        /// The clips to choose from on entry.
        variants: Vec<ActionVariantDef>,
        /// Whether the clip repeats.
        #[serde(default = "yes")]
        looping: bool,
        /// Playback speed, above 0.
        #[serde(default = "one")]
        speed: f32,
        /// What happens at the end of a clip that does not repeat.
        #[serde(default)]
        on_finish: ActionFinish,
    },
}

/// One clip of an action state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionVariantDef {
    /// The clip's name in the archetype.
    pub clip: String,
    /// Relative chance, above 0.
    #[serde(default = "one")]
    pub weight: f32,
}

/// What an action state does when its clip ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionFinish {
    /// Keep the last pose.
    #[default]
    Hold,
    /// Go to this state.
    TransitionTo(String),
}

/// Whether the body follows the ground in a state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroundPinMode {
    /// As the agent is set up.
    #[default]
    Inherit,
    /// The state keeps the body where it is.
    None,
}

/// One transition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionTransitionDef {
    /// The state it leaves.
    pub from: TransitionFrom,
    /// The state it enters.
    pub to: String,
    /// Blend time in seconds, in `[0, 5]`.
    #[serde(default = "default_duration")]
    pub duration_s: f32,
    /// The blend curve.
    #[serde(default)]
    pub curve: BlendCurveDef,
    /// How the entered clip lines up with the left one.
    #[serde(default)]
    pub sync: SyncModeDef,
    /// The earliest phase, in `[0, 1]`, at which the state can be left.
    #[serde(default)]
    pub exit_time: Option<f32>,
}

/// The state a transition leaves.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TransitionFrom {
    /// This state. It wins over [`Self::Any`].
    State(String),
    /// Every state.
    Any,
}

/// The shape of a blend over time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlendCurveDef {
    /// Constant rate.
    Linear,
    /// Slow at both ends.
    #[default]
    Smoothstep,
}

/// How the entered clip lines up with the left one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncModeDef {
    /// Start at the beginning.
    #[default]
    None,
    /// Start at the same phase.
    NormalizedPhase,
    /// Start at the marker with this name.
    Marker(String),
}

/// A layer above the state's pose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdditiveLayerDef {
    /// Unique name.
    pub name: String,
    /// The weight slot, `0..=3`. A brain drives it with an `AdditiveWeight` output. Layers can share a slot.
    pub slot: u8,
    /// The clip's name in the archetype.
    pub clip: String,
    /// How the layer combines with the pose below.
    #[serde(default)]
    pub mode: LayerBlendMode,
    /// The pose an additive clip is measured from.
    #[serde(default)]
    pub reference: AdditiveRef,
    /// Whether the clip repeats.
    #[serde(default = "yes")]
    pub looping: bool,
    /// Playback speed, above 0.
    #[serde(default = "one")]
    pub speed: f32,
    /// Joints whose subtrees the layer moves. Empty means the whole skeleton.
    #[serde(default)]
    pub mask_roots: Vec<String>,
}

/// How a layer combines with the pose below.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayerBlendMode {
    /// Adds the clip's difference from its reference.
    #[default]
    Additive,
    /// Replaces the pose.
    Override,
}

/// The pose an additive clip is measured from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdditiveRef {
    /// The bind pose.
    #[default]
    BindPose,
    /// The clip's first frame.
    FrameZero,
}

fn default_state() -> String {
    "locomotion".to_owned()
}

fn default_duration() -> f32 {
    0.2
}

fn yes() -> bool {
    true
}

fn one() -> f32 {
    1.0
}

impl CrowdMotionTreeDef {
    /// Reads and validates a `.motiontree.ron` text. Sync markers come back sorted by phase.
    ///
    /// # Errors
    /// `crowd_motion_version`, `crowd_motion_parse` or `crowd_motion_invalid`.
    pub fn from_ron(text: &str) -> Result<Self, AuthoredError> {
        let mut def: Self = FORMAT.read(text)?;
        def.validate()?;
        sort_markers(&mut def.sync_markers);
        Ok(def)
    }

    /// The canonical text, with the sync markers sorted by phase. Reading it back and writing that gives the
    /// same bytes.
    ///
    /// # Errors
    /// The error [`Self::validate`] reports: an invalid value is not written.
    pub fn to_ron_string(&self) -> Result<String, AuthoredError> {
        self.validate()?;
        let mut sorted = self.clone();
        sort_markers(&mut sorted.sync_markers);
        FORMAT.write(&sorted)
    }

    /// Checks every rule of `docs/formats/crowds.md` § 3.3.
    ///
    /// # Errors
    /// `crowd_motion_version` or `crowd_motion_invalid` with the path of the refused field.
    pub fn validate(&self) -> Result<(), AuthoredError> {
        FORMAT.check_version_number(self.format_version)?;
        FORMAT.check_name("name", &self.name)?;
        FORMAT.check_count("states", self.states.len(), 1, MAX_MOTION_STATES)?;
        FORMAT.check_count("transitions", self.transitions.len(), 0, MAX_MOTION_TRANSITIONS)?;
        FORMAT.check_count(
            "additive_layers",
            self.additive_layers.len(),
            0,
            MAX_ADDITIVE_LAYERS,
        )?;
        self.terrain.validate()?;
        check_sync_markers(&FORMAT, &self.sync_markers)?;
        FORMAT.check_unique_names(self.states.iter().map(|s| s.name.as_str()), |i| {
            format!("states[{i}].name")
        })?;
        self.check_state("default_state", &self.default_state)?;
        for (index, state) in self.states.iter().enumerate() {
            self.check_kind(&format!("states[{index}].kind"), &state.kind)?;
        }
        self.check_transitions()?;
        self.check_layers()
    }

    fn check_state(&self, at: &str, name: &str) -> Result<(), AuthoredError> {
        if self.states.iter().any(|s| s.name == name) {
            return Ok(());
        }
        Err(FORMAT.invalid(at, format!("unknown state {name:?}")))
    }

    fn check_kind(&self, at: &str, kind: &MotionStateKind) -> Result<(), AuthoredError> {
        let MotionStateKind::Action {
            variants,
            speed,
            on_finish,
            ..
        } = kind
        else {
            return Ok(());
        };
        FORMAT.check_count(&format!("{at}.variants"), variants.len(), 1, MAX_ACTION_VARIANTS)?;
        for (index, variant) in variants.iter().enumerate() {
            FORMAT.check_name(&format!("{at}.variants[{index}].clip"), &variant.clip)?;
            FORMAT.check_positive(&format!("{at}.variants[{index}].weight"), variant.weight)?;
        }
        FORMAT.check_positive(&format!("{at}.speed"), *speed)?;
        match on_finish {
            ActionFinish::Hold => Ok(()),
            ActionFinish::TransitionTo(state) => self.check_state(&format!("{at}.on_finish"), state),
        }
    }

    fn check_transitions(&self) -> Result<(), AuthoredError> {
        let mut pairs = BTreeSet::new();
        for (index, transition) in self.transitions.iter().enumerate() {
            let at = format!("transitions[{index}]");
            if let TransitionFrom::State(from) = &transition.from {
                self.check_state(&format!("{at}.from"), from)?;
            }
            self.check_state(&format!("{at}.to"), &transition.to)?;
            FORMAT.check_range(&format!("{at}.duration_s"), transition.duration_s, 0.0, 5.0)?;
            if let Some(exit) = transition.exit_time {
                FORMAT.check_range(&format!("{at}.exit_time"), exit, 0.0, 1.0)?;
            }
            if let SyncModeDef::Marker(marker) = &transition.sync {
                FORMAT.check_name(&format!("{at}.sync"), marker)?;
            }
            if !pairs.insert((&transition.from, &transition.to)) {
                return Err(FORMAT.invalid(at, "an earlier transition has the same from and to"));
            }
        }
        Ok(())
    }

    fn check_layers(&self) -> Result<(), AuthoredError> {
        FORMAT.check_unique_names(self.additive_layers.iter().map(|l| l.name.as_str()), |i| {
            format!("additive_layers[{i}].name")
        })?;
        for (index, layer) in self.additive_layers.iter().enumerate() {
            let at = format!("additive_layers[{index}]");
            if layer.slot >= ADDITIVE_SLOTS {
                return Err(FORMAT.invalid(
                    format!("{at}.slot"),
                    format!("{} is outside 0..={}", layer.slot, ADDITIVE_SLOTS - 1),
                ));
            }
            FORMAT.check_name(&format!("{at}.clip"), &layer.clip)?;
            FORMAT.check_positive(&format!("{at}.speed"), layer.speed)?;
            let roots = format!("{at}.mask_roots");
            FORMAT.check_count(&roots, layer.mask_roots.len(), 0, MAX_MASK_ROOTS)?;
            FORMAT.check_unique_names(layer.mask_roots.iter().map(String::as_str), |i| {
                format!("{roots}[{i}]")
            })?;
        }
        Ok(())
    }
}

impl TerrainAdaptDef {
    fn validate(&self) -> Result<(), AuthoredError> {
        FORMAT.check_range("terrain.max_slope_lean_deg", self.max_slope_lean_deg, 0.0, 45.0)?;
        FORMAT.check_range("terrain.counter_lean_scale", self.counter_lean_scale, 0.0, 1.0)?;
        FORMAT.check_range("terrain.stance_span_m", self.stance_span_m, 0.0, 2.0)?;
        FORMAT.check_range("terrain.max_pelvis_drop_m", self.max_pelvis_drop_m, 0.0, 1.0)?;
        FORMAT.check_positive("terrain.slope_smooth_hz", self.slope_smooth_hz)?;
        FORMAT.check_range("terrain.slope_smooth_hz", self.slope_smooth_hz, 0.0, 120.0)
    }
}

/// Sorts every clip's markers by phase.
pub(crate) fn sort_markers(clips: &mut [ClipSyncMarkersDef]) {
    for clip in clips {
        clip.markers.sort_by(|a, b| a.phase.total_cmp(&b.phase));
    }
}

/// Checks a `sync_markers` list for the format that holds it.
pub(crate) fn check_sync_markers(
    format: &AuthoredFormat,
    clips: &[ClipSyncMarkersDef],
) -> Result<(), AuthoredError> {
    format.check_count("sync_markers", clips.len(), 0, MAX_SYNC_MARKERS)?;
    format.check_unique_names(clips.iter().map(|c| c.clip.as_str()), |i| {
        format!("sync_markers[{i}].clip")
    })?;
    for (index, clip) in clips.iter().enumerate() {
        let at = format!("sync_markers[{index}].markers");
        format.check_count(&at, clip.markers.len(), 1, MAX_SYNC_MARKERS)?;
        for (marker_index, marker) in clip.markers.iter().enumerate() {
            format.check_name(&format!("{at}[{marker_index}].name"), &marker.name)?;
            let phase = format!("{at}[{marker_index}].phase");
            format.check_finite(&phase, marker.phase)?;
            if !(0.0..1.0).contains(&marker.phase) {
                return Err(format.invalid(phase, format!("{} is outside [0, 1)", marker.phase)));
            }
            if clip.markers[..marker_index]
                .iter()
                .any(|m| m.phase == marker.phase)
            {
                return Err(format.invalid(phase, "an earlier marker has the same phase"));
            }
        }
    }
    Ok(())
}

/// Older versions a loader can read. Version 1 is the first, so there are none.
#[must_use]
pub fn crowd_motion_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Migrates a `.motiontree.ron` text to the current version. Version 1 text comes back unchanged.
///
/// # Errors
/// `crowd_motion_version` for every other version, `crowd_motion_parse` when there is no version.
pub fn migrate_crowd_motion_ron(text: &str) -> Result<String, AuthoredError> {
    FORMAT.check_version(text)?;
    Ok(text.to_owned())
}

/// The shape of the format, hashed by `cargo xtask check-formats`.
#[must_use]
pub fn crowd_motion_schema_fingerprint() -> String {
    join_field_lists(&[
        serde_field_names::<CrowdMotionTreeDef>(),
        serde_field_names::<TerrainAdaptDef>(),
        serde_field_names::<ClipSyncMarkersDef>(),
        serde_field_names::<MotionSyncMarkerDef>(),
        serde_field_names::<MotionStateDef>(),
        serde_field_names::<ActionVariantDef>(),
        serde_field_names::<MotionTransitionDef>(),
        serde_field_names::<AdditiveLayerDef>(),
        serde_variant_names::<MotionStateKind>(),
        serde_variant_shapes::<MotionStateKind>(),
        serde_variant_names::<ActionFinish>(),
        serde_variant_shapes::<ActionFinish>(),
        serde_variant_names::<GroundPinMode>(),
        serde_variant_names::<TransitionFrom>(),
        serde_variant_shapes::<TransitionFrom>(),
        serde_variant_names::<BlendCurveDef>(),
        serde_variant_names::<SyncModeDef>(),
        serde_variant_shapes::<SyncModeDef>(),
        serde_variant_names::<LayerBlendMode>(),
        serde_variant_names::<AdditiveRef>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"(
    format_version: 1,
    name: "troop",
    sync_markers: [
        (clip: "walk", markers: [(name: "right_foot", phase: 0.5), (name: "left_foot", phase: 0.0)]),
    ],
    states: [
        (name: "locomotion", kind: Locomotion),
        // `None` keeps the body where the state puts it.
        (name: "sit", kind: Action(variants: [(clip: "sit_loop")]), allow_foot_lock: false, ground_pin: None),
        (name: "fall", kind: Action(
            variants: [(clip: "fall_a", weight: 2.0), (clip: "fall_b")],
            looping: false,
            speed: 1.5,
            on_finish: TransitionTo("sit"),
        )),
    ],
    transitions: [
        (from: State("locomotion"), to: "sit", sync: NormalizedPhase, exit_time: Some(0.5)),
        (from: Any, to: "locomotion", duration_s: 0.3, curve: Linear, sync: Marker("left_foot")),
    ],
    additive_layers: [(name: "aim", slot: 3, clip: "aim_offset", reference: FrameZero, mask_roots: ["spine"])],
)"#;

    fn load(from: &str, to: &str) -> Result<CrowdMotionTreeDef, AuthoredError> {
        assert!(SAMPLE.contains(from), "{from} is not in the sample");
        CrowdMotionTreeDef::from_ron(&SAMPLE.replacen(from, to, 1))
    }

    /// Replaces `from` by `to` in the sample and checks that the result is refused at `path`.
    fn refused(from: &str, to: &str, path: &str) {
        match load(from, to) {
            Err(AuthoredError::Invalid {
                code, path: found, ..
            }) => {
                assert_eq!((code, found.as_str()), ("crowd_motion_invalid", path), "{to}");
            }
            other => panic!("{to}: {other:?}"),
        }
    }

    #[test]
    fn a_written_tree_reads_back_and_writes_the_same_bytes() {
        let tree = CrowdMotionTreeDef::from_ron(SAMPLE).expect("the sample loads");
        let text = tree.to_ron_string().expect("writes");
        let back = CrowdMotionTreeDef::from_ron(&text).expect("the written text loads");
        assert_eq!(back, tree);
        assert_eq!(back.to_ron_string().expect("writes"), text);
        assert_eq!(migrate_crowd_motion_ron(SAMPLE).expect("version 1"), SAMPLE);
    }

    #[test]
    fn markers_are_sorted_by_phase_on_load_and_on_write() {
        let mut tree = CrowdMotionTreeDef::from_ron(SAMPLE).expect("the sample loads");
        assert_eq!(tree.sync_markers[0].markers[0].name, "left_foot");
        let sorted = tree.to_ron_string().expect("writes");
        tree.sync_markers[0].markers.reverse();
        assert_eq!(tree.to_ron_string().expect("writes"), sorted);
    }

    #[test]
    fn left_out_fields_take_the_documented_defaults() {
        let tree = CrowdMotionTreeDef::from_ron(SAMPLE).expect("the sample loads");
        assert_eq!(tree.default_state, "locomotion");
        assert_eq!(tree.terrain, TerrainAdaptDef::default());
        assert!(tree.states[0].allow_foot_lock);
        assert_eq!(tree.states[0].ground_pin, GroundPinMode::Inherit);
        assert_eq!(tree.states[1].ground_pin, GroundPinMode::None);
        assert_eq!(
            tree.states[1].kind,
            MotionStateKind::Action {
                variants: vec![ActionVariantDef {
                    clip: "sit_loop".into(),
                    weight: 1.0
                }],
                looping: true,
                speed: 1.0,
                on_finish: ActionFinish::Hold,
            }
        );
        assert_eq!(
            (tree.transitions[0].duration_s, tree.transitions[0].curve),
            (0.2, BlendCurveDef::Smoothstep)
        );
        let layer = &tree.additive_layers[0];
        assert_eq!(
            (layer.mode, layer.looping, layer.speed),
            (LayerBlendMode::Additive, true, 1.0)
        );
        let partial = load("sync_markers: [", "terrain: (enabled: false), sync_markers: [").expect("loads");
        assert_eq!(partial.terrain.max_slope_lean_deg, 20.0);
    }

    #[test]
    fn version_and_shape_errors_have_their_own_codes() {
        let code = |from: &str, to: &str| load(from, to).map_err(|e| e.code());
        assert_eq!(
            code("format_version: 1", "format_version: 2"),
            Err("crowd_motion_version")
        );
        assert_eq!(
            code("name: \"troop\"", "title: \"troop\""),
            Err("crowd_motion_parse")
        );
        assert_eq!(code("speed: 1.5", "rate: 1.5"), Err("crowd_motion_parse"));
        assert_eq!(
            code("phase: 0.5", "phase: 0.5, side: 1"),
            Err("crowd_motion_parse")
        );
        assert!(migrate_crowd_motion_ron("(format_version: 3)").is_err());
    }

    #[test]
    fn values_out_of_range_are_refused_at_their_path() {
        let terrain = "sync_markers: [";
        let with = |field: &str| format!("terrain: ({field}), sync_markers: [");
        refused(
            terrain,
            &with("max_slope_lean_deg: 46.0"),
            "terrain.max_slope_lean_deg",
        );
        refused(
            terrain,
            &with("counter_lean_scale: 1.1"),
            "terrain.counter_lean_scale",
        );
        refused(terrain, &with("stance_span_m: -0.1"), "terrain.stance_span_m");
        refused(
            terrain,
            &with("max_pelvis_drop_m: NaN"),
            "terrain.max_pelvis_drop_m",
        );
        refused(terrain, &with("slope_smooth_hz: 0.0"), "terrain.slope_smooth_hz");
        refused(
            terrain,
            &with("slope_smooth_hz: 121.0"),
            "terrain.slope_smooth_hz",
        );

        refused("name: \"troop\"", "name: \"\"", "name");
        refused(
            "name: \"troop\",",
            "name: \"troop\", default_state: \"run\",",
            "default_state",
        );
        refused("name: \"fall\"", "name: \"sit\"", "states[2].name");
        refused("phase: 0.5", "phase: 1.0", "sync_markers[0].markers[0].phase");
        refused("phase: 0.5", "phase: 0.0", "sync_markers[0].markers[1].phase");
        refused("[(clip: \"sit_loop\")]", "[]", "states[1].kind.variants");
        refused("weight: 2.0", "weight: 0.0", "states[2].kind.variants[0].weight");
        refused("speed: 1.5", "speed: -1.0", "states[2].kind.speed");
        refused(
            "TransitionTo(\"sit\")",
            "TransitionTo(\"run\")",
            "states[2].kind.on_finish",
        );
        refused("State(\"locomotion\")", "State(\"run\")", "transitions[0].from");
        refused("to: \"sit\"", "to: \"run\"", "transitions[0].to");
        refused("duration_s: 0.3", "duration_s: 5.1", "transitions[1].duration_s");
        refused("Some(0.5)", "Some(1.5)", "transitions[0].exit_time");
        refused(
            "transitions: [",
            "transitions: [(from: Any, to: \"locomotion\"),",
            "transitions[2]",
        );
        refused("slot: 3", "slot: 4", "additive_layers[0].slot");
        refused(
            "[\"spine\"]",
            "[\"spine\", \"spine\"]",
            "additive_layers[0].mask_roots[1]",
        );
    }

    #[test]
    fn counts_have_limits() {
        let base = CrowdMotionTreeDef::from_ron(SAMPLE).expect("the sample loads");
        let mut tree = base.clone();
        for i in tree.states.len()..MAX_MOTION_STATES {
            tree.states.push(MotionStateDef {
                name: format!("state_{i}"),
                ..base.states[0].clone()
            });
        }
        assert_eq!(tree.validate(), Ok(()));
        tree.states.push(MotionStateDef {
            name: "one_more".into(),
            ..base.states[0].clone()
        });
        assert!(matches!(tree.validate(), Err(AuthoredError::Invalid { path, .. }) if path == "states"));
        let mut tree = base.clone();
        tree.additive_layers = vec![base.additive_layers[0].clone(); MAX_ADDITIVE_LAYERS + 1];
        assert!(
            matches!(tree.validate(), Err(AuthoredError::Invalid { path, .. }) if path == "additive_layers")
        );
    }
}
