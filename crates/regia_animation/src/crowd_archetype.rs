// SPDX-License-Identifier: MPL-2.0
//! Crowd archetypes as data: `.crowdarchetype.ron` v1 (registry `crowd-archetype`, `docs/formats/crowds.md` § 6).
//!
//! The file names everything one kind of crowd agent is built from: its skeleton, level-of-detail meshes,
//! clips, gaits, motion tree, brain and bake settings. The cook turns it into a `.crowdbake.bin`. This module
//! holds the file types, the checks that need no other file, and the canonical writer. Whether the named files
//! exist, and whether a [`GaitSpeedDef::Auto`] clip has root motion, is checked by the cook.

use regia_asset::authored::{AuthoredError, AuthoredFormat};
use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes};
use serde::{Deserialize, Serialize};

use crate::crowd_motion::{CROWD_MOTION_SUFFIX, ClipSyncMarkersDef, MotionSyncMarkerDef};
use crate::crowd_motion::{check_sync_markers, sort_markers};

/// The registry name of the format.
pub const CROWD_ARCHETYPE_FORMAT: &str = "crowd-archetype";
/// The `.crowdarchetype.ron` version this build reads and writes.
pub const CROWD_ARCHETYPE_FORMAT_VERSION: u32 = 1;
/// The file suffix.
pub const CROWD_ARCHETYPE_SUFFIX: &str = ".crowdarchetype.ron";

/// Most level-of-detail meshes.
pub const MAX_ARCHETYPE_LODS: usize = 8;
/// Most clips, and the most gaits.
pub const MAX_ARCHETYPE_CLIPS: usize = 64;
/// Most tags.
pub const MAX_ARCHETYPE_TAGS: usize = 32;
/// Most impostor pose frames over all clips.
pub const MAX_IMPOSTOR_FRAMES: u32 = 64;
/// The suffix of the brain files an archetype can name.
const BRAIN_SUFFIX: &str = ".crowdbrain.ron";

const FORMAT: AuthoredFormat = AuthoredFormat {
    name: CROWD_ARCHETYPE_FORMAT,
    version: CROWD_ARCHETYPE_FORMAT_VERSION,
    max_bytes: 1 << 20,
    version_code: "crowd_archetype_version",
    parse_code: "crowd_archetype_parse",
    invalid_code: "crowd_archetype_invalid",
};

/// A `.crowdarchetype.ron` file. Every path is project-relative with `/` separators.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrowdArchetypeDef {
    /// [`CROWD_ARCHETYPE_FORMAT_VERSION`].
    pub format_version: u32,
    /// The archetype's name. A `.crowdplace.ron` names it.
    pub name: String,
    /// The imported skinned mesh or skeleton asset.
    pub skeleton: String,
    /// The level-of-detail meshes, the most detailed first.
    pub meshes: Vec<ArchetypeMeshDef>,
    /// The clips, with unique names.
    pub clips: Vec<ArchetypeClipDef>,
    /// The locomotion clips and their speeds.
    pub gaits: Vec<ArchetypeGaitDef>,
    /// Named sync markers per clip. Empty takes them from the motion tree.
    #[serde(default)]
    pub sync_markers: Vec<ClipSyncMarkersDef>,
    /// The `.motiontree.ron` agents use unless a placement names another.
    #[serde(default)]
    pub motion_tree: Option<String>,
    /// The `.crowdbrain.ron` agents use unless a placement names another.
    #[serde(default)]
    pub brain: Option<String>,
    /// The tint mask image.
    #[serde(default)]
    pub tint_mask: Option<String>,
    /// Bake settings.
    #[serde(default)]
    pub bake: ArchetypeBakeDef,
    /// Tags a `.crowdplace.ron` selects by.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// One level of detail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchetypeMeshDef {
    /// The mesh asset.
    pub mesh: String,
    /// The mesh is used down to this share of the screen height, in `[0, 1]`. Lower than the entry before it.
    pub screen_size: f32,
}

/// One clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchetypeClipDef {
    /// The name motion trees and gaits use.
    pub name: String,
    /// Where the clip comes from.
    pub source: ClipSourceDef,
    /// Whether the clip repeats.
    #[serde(rename = "loop", default = "yes")]
    pub looping: bool,
    /// Whether the clip holds differences from a reference pose.
    #[serde(default)]
    pub additive: bool,
    /// Pose frames in the impostor atlas. `None` lets the bake choose; the numbers add up to at most
    /// [`MAX_IMPOSTOR_FRAMES`].
    #[serde(default)]
    pub impostor_frames: Option<u16>,
}

/// The file a clip is read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipSourceDef {
    /// The animation asset.
    pub path: String,
    /// The take inside the file. `None` takes the only one.
    #[serde(default)]
    pub take: Option<String>,
}

/// One gait.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchetypeGaitDef {
    /// A clip of the same file that is not additive.
    pub clip: String,
    /// The speed the clip walks at.
    #[serde(default)]
    pub speed_mps: GaitSpeedDef,
}

/// Where a gait's speed comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum GaitSpeedDef {
    /// Measured from the clip's root motion. A clip without root motion is refused by the cook.
    #[default]
    Auto,
    /// This many meters per second, 0 or more.
    Fixed(f32),
}

/// Bake settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArchetypeBakeDef {
    /// The texel format of the clip texture.
    pub clip_tex_format: ClipTexFormatDef,
    /// Whether to bake an impostor atlas.
    pub impostor: bool,
    /// Views along one side of the hemi-octahedral impostor grid, in `2..=16`.
    pub impostor_views: u8,
}

impl Default for ArchetypeBakeDef {
    fn default() -> Self {
        Self {
            clip_tex_format: ClipTexFormatDef::Rgba16Float,
            impostor: true,
            impostor_views: 8,
        }
    }
}

/// The texel format of a clip texture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipTexFormatDef {
    /// Four half floats.
    #[default]
    Rgba16Float,
    /// Four floats.
    Rgba32Float,
}

fn yes() -> bool {
    true
}

impl CrowdArchetypeDef {
    /// Reads and validates a `.crowdarchetype.ron` text. Sync markers come back sorted by phase.
    ///
    /// # Errors
    /// `crowd_archetype_version`, `crowd_archetype_parse` or `crowd_archetype_invalid`.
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

    /// Checks every rule of `docs/formats/crowds.md` § 6.3.
    ///
    /// # Errors
    /// `crowd_archetype_version` or `crowd_archetype_invalid` with the path of the refused field.
    pub fn validate(&self) -> Result<(), AuthoredError> {
        FORMAT.check_version_number(self.format_version)?;
        FORMAT.check_name("name", &self.name)?;
        FORMAT.check_project_path("skeleton", &self.skeleton, "")?;
        FORMAT.check_count("meshes", self.meshes.len(), 1, MAX_ARCHETYPE_LODS)?;
        FORMAT.check_count("clips", self.clips.len(), 1, MAX_ARCHETYPE_CLIPS)?;
        FORMAT.check_count("gaits", self.gaits.len(), 1, MAX_ARCHETYPE_CLIPS)?;
        self.check_meshes()?;
        self.check_clips()?;
        self.check_gaits()?;
        check_sync_markers(&FORMAT, &self.sync_markers)?;
        for (index, markers) in self.sync_markers.iter().enumerate() {
            self.check_clip(&format!("sync_markers[{index}].clip"), &markers.clip)?;
        }
        if let Some(tree) = &self.motion_tree {
            FORMAT.check_project_path("motion_tree", tree, CROWD_MOTION_SUFFIX)?;
        }
        if let Some(brain) = &self.brain {
            FORMAT.check_project_path("brain", brain, BRAIN_SUFFIX)?;
        }
        if let Some(mask) = &self.tint_mask {
            FORMAT.check_project_path("tint_mask", mask, "")?;
        }
        FORMAT.check_count(
            "bake.impostor_views",
            usize::from(self.bake.impostor_views),
            2,
            16,
        )?;
        FORMAT.check_count("tags", self.tags.len(), 0, MAX_ARCHETYPE_TAGS)?;
        FORMAT.check_unique_names(self.tags.iter().map(String::as_str), |i| format!("tags[{i}]"))
    }

    fn check_meshes(&self) -> Result<(), AuthoredError> {
        for (index, lod) in self.meshes.iter().enumerate() {
            FORMAT.check_project_path(&format!("meshes[{index}].mesh"), &lod.mesh, "")?;
            let at = format!("meshes[{index}].screen_size");
            FORMAT.check_range(&at, lod.screen_size, 0.0, 1.0)?;
            if index > 0 && lod.screen_size >= self.meshes[index - 1].screen_size {
                return Err(FORMAT.invalid(at, "must be lower than the entry before it"));
            }
        }
        Ok(())
    }

    fn check_clips(&self) -> Result<(), AuthoredError> {
        FORMAT.check_unique_names(self.clips.iter().map(|c| c.name.as_str()), |i| {
            format!("clips[{i}].name")
        })?;
        let mut frames = 0;
        for (index, clip) in self.clips.iter().enumerate() {
            FORMAT.check_project_path(&format!("clips[{index}].source.path"), &clip.source.path, "")?;
            if let Some(take) = &clip.source.take {
                FORMAT.check_name(&format!("clips[{index}].source.take"), take)?;
            }
            frames += u32::from(clip.impostor_frames.unwrap_or(0));
            if frames > MAX_IMPOSTOR_FRAMES {
                return Err(FORMAT.invalid(
                    format!("clips[{index}].impostor_frames"),
                    format!("the clips ask for more than {MAX_IMPOSTOR_FRAMES} frames together"),
                ));
            }
        }
        Ok(())
    }

    fn check_clip(&self, at: &str, name: &str) -> Result<&ArchetypeClipDef, AuthoredError> {
        self.clips
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| FORMAT.invalid(at, format!("unknown clip {name:?}")))
    }

    fn check_gaits(&self) -> Result<(), AuthoredError> {
        FORMAT.check_unique_names(self.gaits.iter().map(|g| g.clip.as_str()), |i| {
            format!("gaits[{i}].clip")
        })?;
        for (index, gait) in self.gaits.iter().enumerate() {
            let at = format!("gaits[{index}].clip");
            if self.check_clip(&at, &gait.clip)?.additive {
                return Err(FORMAT.invalid(at, format!("clip {:?} is additive", gait.clip)));
            }
            if let GaitSpeedDef::Fixed(speed) = gait.speed_mps {
                FORMAT.check_range(&format!("gaits[{index}].speed_mps"), speed, 0.0, f32::MAX)?;
            }
        }
        Ok(())
    }
}

/// Older versions a loader can read. Version 1 is the first, so there are none.
#[must_use]
pub fn crowd_archetype_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Migrates a `.crowdarchetype.ron` text to the current version. Version 1 text comes back unchanged.
///
/// # Errors
/// `crowd_archetype_version` for every other version, `crowd_archetype_parse` when there is no version.
pub fn migrate_crowd_archetype_ron(text: &str) -> Result<String, AuthoredError> {
    FORMAT.check_version(text)?;
    Ok(text.to_owned())
}

/// The shape of the format, hashed by `cargo xtask check-formats`.
#[must_use]
pub fn crowd_archetype_schema_fingerprint() -> String {
    join_field_lists(&[
        serde_field_names::<CrowdArchetypeDef>(),
        serde_field_names::<ArchetypeMeshDef>(),
        serde_field_names::<ArchetypeClipDef>(),
        serde_field_names::<ClipSourceDef>(),
        serde_field_names::<ArchetypeGaitDef>(),
        serde_field_names::<ClipSyncMarkersDef>(),
        serde_field_names::<MotionSyncMarkerDef>(),
        serde_field_names::<ArchetypeBakeDef>(),
        serde_variant_names::<GaitSpeedDef>(),
        serde_variant_shapes::<GaitSpeedDef>(),
        serde_variant_names::<ClipTexFormatDef>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"(
    format_version: 1,
    name: "trooper",
    skeleton: "chars/trooper.glb",
    meshes: [(mesh: "chars/trooper.glb", screen_size: 0.3), (mesh: "chars/trooper_lod1.glb", screen_size: 0.0)],
    clips: [
        (name: "walk", source: (path: "anim/walk.glb"), impostor_frames: Some(12)),
        (name: "run", source: (path: "anim/moves.glb", take: Some("run"))),
        (name: "aim", source: (path: "anim/aim.glb"), loop: false, additive: true),
    ],
    gaits: [(clip: "walk"), (clip: "run", speed_mps: Fixed(4.2))],
    motion_tree: Some("anim/troop.motiontree.ron"),
    brain: Some("ai/troop.crowdbrain.ron"),
    tags: ["troop"],
)"#;

    fn load(from: &str, to: &str) -> Result<CrowdArchetypeDef, AuthoredError> {
        assert!(SAMPLE.contains(from), "{from} is not in the sample");
        CrowdArchetypeDef::from_ron(&SAMPLE.replacen(from, to, 1))
    }

    /// Replaces `from` by `to` in the sample and checks that the result is refused at `path`.
    fn refused(from: &str, to: &str, path: &str) {
        match load(from, to) {
            Err(AuthoredError::Invalid {
                code, path: found, ..
            }) => {
                assert_eq!((code, found.as_str()), ("crowd_archetype_invalid", path), "{to}");
            }
            other => panic!("{to}: {other:?}"),
        }
    }

    #[test]
    fn a_written_archetype_reads_back_and_writes_the_same_bytes() {
        let archetype = CrowdArchetypeDef::from_ron(SAMPLE).expect("the sample loads");
        let text = archetype.to_ron_string().expect("writes");
        let back = CrowdArchetypeDef::from_ron(&text).expect("the written text loads");
        assert_eq!(back, archetype);
        assert_eq!(back.to_ron_string().expect("writes"), text);
        assert_eq!(migrate_crowd_archetype_ron(SAMPLE).expect("version 1"), SAMPLE);
    }

    #[test]
    fn left_out_fields_take_the_documented_defaults() {
        let archetype = CrowdArchetypeDef::from_ron(SAMPLE).expect("the sample loads");
        assert!(archetype.clips[0].looping && !archetype.clips[0].additive);
        assert_eq!(archetype.clips[1].impostor_frames, None);
        assert_eq!(archetype.gaits[0].speed_mps, GaitSpeedDef::Auto);
        assert_eq!(archetype.bake, ArchetypeBakeDef::default());
        assert!(archetype.sync_markers.is_empty() && archetype.tint_mask.is_none());
        let baked = load("tags:", "bake: (impostor: false), tags:").expect("loads");
        assert_eq!((baked.bake.impostor, baked.bake.impostor_views), (false, 8));
    }

    #[test]
    fn version_and_shape_errors_have_their_own_codes() {
        let code = |from: &str, to: &str| load(from, to).map_err(|e| e.code());
        assert_eq!(
            code("format_version: 1", "format_version: 9"),
            Err("crowd_archetype_version")
        );
        assert_eq!(
            code("loop: false", "looping: false"),
            Err("crowd_archetype_parse")
        );
        assert_eq!(code("name: \"trooper\",", ""), Err("crowd_archetype_parse"));
        assert!(migrate_crowd_archetype_ron("(format_version: 2)").is_err());
    }

    #[test]
    fn values_out_of_range_are_refused_at_their_path() {
        refused("name: \"trooper\"", "name: \"\"", "name");
        refused("skeleton: \"chars", "skeleton: \"/chars", "skeleton");
        refused("skeleton: \"chars", "skeleton: \"../chars", "skeleton");
        refused("screen_size: 0.0", "screen_size: 0.3", "meshes[1].screen_size");
        refused("screen_size: 0.3", "screen_size: 1.3", "meshes[0].screen_size");
        refused("name: \"run\"", "name: \"walk\"", "clips[1].name");
        refused("Some(12)", "Some(65)", "clips[0].impostor_frames");
        refused("(clip: \"walk\")", "(clip: \"jog\")", "gaits[0].clip");
        refused("(clip: \"walk\")", "(clip: \"aim\")", "gaits[0].clip");
        refused("(clip: \"walk\")", "(clip: \"run\")", "gaits[1].clip");
        refused("Fixed(4.2)", "Fixed(-4.2)", "gaits[1].speed_mps");
        refused("troop.motiontree.ron", "troop.ron", "motion_tree");
        refused("troop.crowdbrain.ron", "troop.ron", "brain");
        refused("tags:", "bake: (impostor_views: 1), tags:", "bake.impostor_views");
        refused(
            "tags:",
            "bake: (impostor_views: 17), tags:",
            "bake.impostor_views",
        );
        refused(
            "tags:",
            "sync_markers: [(clip: \"jog\", markers: [(name: \"l\", phase: 0.0)])], tags:",
            "sync_markers[0].clip",
        );
        refused("[\"troop\"]", "[\"\"]", "tags[0]");
        refused(
            "gaits: [(clip: \"walk\"), (clip: \"run\", speed_mps: Fixed(4.2))]",
            "gaits: []",
            "gaits",
        );
    }
}
