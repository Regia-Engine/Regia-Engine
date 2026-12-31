// SPDX-License-Identifier: MPL-2.0
//! The `.animedit.ron` authoring sidecar (format v3): what the editor's clip viewer, curve
//! editor and skeleton viewer author on top of imported animation.
//!
//! Clips and skeletons come from glTF import, so editor-authored data — notifies, named float
//! curves, property tracks, a root-motion mode override, sockets and IK chain definitions —
//! lives in one sidecar per source (e.g. `Fox.glb.animedit.ron`). [`AnimEditDocument::apply_to_clip`]
//! and [`AnimEditDocument::apply_to_skeleton`] merge it into the imported assets; curves bake
//! to the runtime's linear tracks ([`crate::curve_tangents::bake_authored`]).
//!
//! Versioned like every frozen format (`docs/specs/12-assets.md` § 4a): a `format_version`
//! field, a migration table ([`animedit_migration_sources`]) and a schema fingerprint hashed by
//! `cargo xtask check-formats`. Reference: `docs/formats/animedit-ron.md`.

use serde::{Deserialize, Serialize};

use crate::clip::{AnimationClip, NamedCurve, Notify, PropertyTrack, RootMotionMode, RootMotionTrack};
use crate::curve::Curve;
use crate::curve_tangents::{self, CurveKeyHandles};
use crate::skeleton::{Skeleton, SkeletonSocket};

/// The `.animedit.ron` format version. Version 1 is the first freeze; version 2 adds the
/// per-clip end crop ([`ClipEdits::trim_end`]) and stretch ([`ClipEdits::time_scale`]);
/// version 3 adds per-key tangent handles ([`EditCurve::handles`]).
pub const ANIMEDIT_FORMAT_VERSION: u32 = 3;

/// A named two-bone IK chain on a skeleton, authored in the skeleton viewer and referenced by
/// `TwoBoneIK` graph nodes (the graph editor fills the node's joints from it).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct IkChainDef {
    /// Chain name (for example `"LeftLeg"`).
    pub name: String,
    /// `[root, mid, tip]` joint names.
    pub joints: [String; 3],
    /// Optional vec3 parameter name the chain's pole should come from.
    pub pole_param: Option<String>,
}

/// A named float curve authored on a clip (becomes a [`NamedCurve`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct EditCurve {
    /// Curve name (a graph parameter-like value, e.g. `"FootPlant_L"`).
    pub name: String,
    /// The editable curve.
    pub curve: Curve,
    /// Per-key tangent mode and weights. Empty means each key follows its [`crate::curve::CurveKeyKind`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handles: Vec<CurveKeyHandles>,
}

/// A property track authored on a clip (becomes a [`PropertyTrack`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct EditPropertyTrack {
    /// Reflection path of the animated field (`"Transform.translation.y"`).
    pub path: String,
    /// The editable curve.
    pub curve: Curve,
    /// Per-key tangent mode and weights. Empty means each key follows its [`crate::curve::CurveKeyKind`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handles: Vec<CurveKeyHandles>,
}

/// Everything authored on one clip.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClipEdits {
    /// Clip name (matches [`AnimationClip::name`]).
    pub clip: String,
    /// Notifies; replace the imported clip's notifies when applied.
    pub notifies: Vec<Notify>,
    /// Named float curves; added or replaced by name.
    pub curves: Vec<EditCurve>,
    /// Property tracks; added or replaced by path.
    pub property_tracks: Vec<EditPropertyTrack>,
    /// Root-motion extraction mode override (`None` keeps the import's).
    pub root_motion: Option<RootMotionMode>,
    /// End crop in imported-clip seconds: the clip plays only `0..trim_end` of the import
    /// (`None` plays all of it; a value past the import's end is clamped to it). Set by
    /// dragging the clip end in the editor. Since format v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_end: Option<f32>,
    /// Playback stretch applied after the crop: the cropped clip plays `time_scale` times as
    /// long (`None` or 1.0 is unchanged; non-finite or non-positive values are ignored). Set by
    /// Alt-dragging the clip end. Since format v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_scale: Option<f32>,
}

impl ClipEdits {
    /// The stretch factor in effect: [`ClipEdits::time_scale`] when finite and positive, else 1.
    #[must_use]
    pub fn effective_time_scale(&self) -> f32 {
        match self.time_scale {
            Some(scale) if scale.is_finite() && scale > 0.0 => scale,
            _ => 1.0,
        }
    }

    /// The edited clip's length for an import `source_duration` seconds long: the crop
    /// (clamped to the import) times the stretch.
    #[must_use]
    pub fn edited_duration(&self, source_duration: f32) -> f32 {
        let source = if source_duration.is_finite() {
            source_duration.max(0.0)
        } else {
            0.0
        };
        let cropped = match self.trim_end {
            Some(end) if end.is_finite() => end.clamp(0.0, source),
            _ => source,
        };
        cropped * self.effective_time_scale()
    }

    /// Moves the edited clip's end to `new_end` seconds for an import `source_duration` long.
    /// A crop (`stretch` false) keeps the stretch and cuts or restores import time: the crop
    /// becomes `new_end / scale`, clamped to the import, and a crop that reaches the import's
    /// end is cleared. A stretch keeps the crop and sets the scale to `new_end / cropped`,
    /// clamped to [`MIN_TIME_SCALE`]`..=`[`MAX_TIME_SCALE`]; a scale of 1 is cleared. The edited
    /// end is held at least [`MIN_CLIP_LENGTH`] seconds. Non-finite input changes nothing.
    pub fn resize_end(&mut self, source_duration: f32, new_end: f32, stretch: bool) {
        if !new_end.is_finite() || !source_duration.is_finite() || source_duration <= 0.0 {
            return;
        }
        let new_end = new_end.max(MIN_CLIP_LENGTH);
        if stretch {
            let cropped = self.edited_duration(source_duration) / self.effective_time_scale();
            if cropped <= 0.0 {
                return;
            }
            let scale = (new_end / cropped).clamp(MIN_TIME_SCALE, MAX_TIME_SCALE);
            self.time_scale = ((scale - 1.0).abs() > 1e-4).then_some(scale);
        } else {
            let crop = (new_end / self.effective_time_scale()).min(source_duration);
            self.trim_end = (source_duration - crop > 1e-4).then_some(crop);
        }
    }
}

/// The shortest edited clip [`ClipEdits::resize_end`] makes, seconds.
pub const MIN_CLIP_LENGTH: f32 = 1.0 / 60.0;
/// The smallest stretch [`ClipEdits::resize_end`] sets.
pub const MIN_TIME_SCALE: f32 = 0.05;
/// The largest stretch [`ClipEdits::resize_end`] sets.
pub const MAX_TIME_SCALE: f32 = 20.0;

/// The on-disk document.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AnimEditDocument {
    /// Format version of this file.
    pub format_version: u32,
    /// Sockets added or replaced (by name) on the skeleton.
    pub sockets: Vec<SkeletonSocket>,
    /// IK chains defined on the skeleton.
    pub ik_chains: Vec<IkChainDef>,
    /// Per-clip edits.
    pub clips: Vec<ClipEdits>,
}

impl Default for AnimEditDocument {
    fn default() -> Self {
        Self {
            format_version: ANIMEDIT_FORMAT_VERSION,
            sockets: Vec::new(),
            ik_chains: Vec::new(),
            clips: Vec::new(),
        }
    }
}

/// Errors loading an `.animedit.ron`.
#[derive(Debug, thiserror::Error)]
pub enum AnimEditError {
    /// RON parse error.
    #[error("animedit RON parse error: {0}")]
    RonParse(#[from] ron::error::SpannedError),
    /// RON write error.
    #[error("animedit RON write error: {0}")]
    RonWrite(#[from] ron::Error),
    /// No migration reaches the current version.
    #[error(
        "animedit format version {0} is unknown (current is {ANIMEDIT_FORMAT_VERSION}); no migration reaches it"
    )]
    UnknownVersion(u32),
    /// The document is malformed (missing version field, bad data).
    #[error("invalid animedit document: {0}")]
    Invalid(String),
}

/// One migration step `from → from + 1`.
#[derive(Clone, Copy)]
pub struct AnimEditMigration {
    /// Version read.
    pub from: u32,
    /// Applies the transformation in place.
    pub apply: fn(&mut AnimEditDocument) -> Result<(), String>,
}

/// Fills empty handle lists from each key's stored slopes. A list that already has handles is left
/// alone, so a file that stored them is not rewritten by inference.
fn migrate_v2_handles(document: &mut AnimEditDocument) -> Result<(), String> {
    for clip in &mut document.clips {
        for edit in &mut clip.curves {
            if edit.handles.is_empty() {
                edit.handles = curve_tangents::infer_handles(&edit.curve);
            }
        }
        for edit in &mut clip.property_tracks {
            if edit.handles.is_empty() {
                edit.handles = curve_tangents::infer_handles(&edit.curve);
            }
        }
    }
    Ok(())
}

/// Built-in migrations. 1 → 2 only renumbers: the crop and stretch fields it adds are
/// optional and absent from every v1 file, so a v1 clip plays unchanged. 2 → 3 infers a tangent
/// mode for each key and stores the unweighted handle weight; the baked track stays the same.
#[must_use]
pub fn animedit_migrations() -> &'static [AnimEditMigration] {
    &[
        AnimEditMigration {
            from: 1,
            apply: |_| Ok(()),
        },
        AnimEditMigration {
            from: 2,
            apply: migrate_v2_handles,
        },
    ]
}

/// `from` versions of the registered migrations (for `cargo xtask check-formats`).
#[must_use]
pub fn animedit_migration_sources() -> Vec<u32> {
    animedit_migrations().iter().map(|m| m.from).collect()
}

/// The serde field-list fingerprint of the format (every nested struct and enum).
#[must_use]
pub fn animedit_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<AnimEditDocument>(),
        serde_field_names::<IkChainDef>(),
        serde_field_names::<ClipEdits>(),
        serde_field_names::<EditCurve>(),
        serde_field_names::<EditPropertyTrack>(),
        serde_field_names::<Curve>(),
        serde_field_names::<crate::curve::CurveKey>(),
        serde_variant_names::<crate::curve::CurveKeyKind>(),
        serde_variant_names::<crate::curve::CurveExtrapolation>(),
        serde_field_names::<Notify>(),
        serde_field_names::<SkeletonSocket>(),
        serde_field_names::<crate::skeleton::LocalBind>(),
        serde_variant_names::<RootMotionMode>(),
        serde_field_names::<CurveKeyHandles>(),
        serde_variant_names::<crate::curve_tangents::TangentMode>(),
    ])
}

impl AnimEditDocument {
    /// Parses `.animedit.ron` text: peeks the version (newer is rejected even when the body no
    /// longer parses), runs migrations, returns the current-version document.
    ///
    /// # Errors
    ///
    /// Syntax errors, unknown versions, failed migrations.
    pub fn from_ron_str(text: &str) -> Result<Self, AnimEditError> {
        let version = regia_core::version::peek_ron_version(text)
            .map_err(|e| AnimEditError::Invalid(format!("cannot read format_version: {e}")))?;
        if version > ANIMEDIT_FORMAT_VERSION {
            return Err(AnimEditError::UnknownVersion(version));
        }
        let mut document: AnimEditDocument = ron::from_str(text)?;
        migrate_animedit(&mut document, animedit_migrations())?;
        Ok(document)
    }

    /// Serialises at the current version.
    ///
    /// # Errors
    ///
    /// Serialisation failure.
    pub fn to_ron_string(&self) -> Result<String, AnimEditError> {
        let mut document = self.clone();
        document.format_version = ANIMEDIT_FORMAT_VERSION;
        let pretty = regia_core::ron_pretty();
        Ok(ron::ser::to_string_pretty(&document, pretty)?)
    }

    /// The edits of `clip`, if any.
    #[must_use]
    pub fn clip(&self, clip: &str) -> Option<&ClipEdits> {
        self.clips.iter().find(|c| c.clip == clip)
    }

    /// The edits of `clip`, created empty when absent.
    pub fn clip_mut(&mut self, clip: &str) -> &mut ClipEdits {
        if let Some(index) = self.clips.iter().position(|c| c.clip == clip) {
            return &mut self.clips[index];
        }
        self.clips.push(ClipEdits {
            clip: clip.to_string(),
            ..ClipEdits::default()
        });
        let last = self.clips.len() - 1;
        &mut self.clips[last]
    }

    /// The IK chain called `name`.
    #[must_use]
    pub fn ik_chain(&self, name: &str) -> Option<&IkChainDef> {
        self.ik_chains.iter().find(|c| c.name == name)
    }

    /// Merges this document's edits of `clip.name` into `clip`. Returns whether anything applied.
    ///
    /// The crop ([`ClipEdits::trim_end`]) and stretch ([`ClipEdits::time_scale`]) apply to the
    /// imported clip first; notifies, curves and property tracks are authored in the edited
    /// clip's time and are applied after, so they bake over the edited duration.
    pub fn apply_to_clip(&self, clip: &mut AnimationClip) -> bool {
        let Some(edits) = self.clip(&clip.name) else {
            return false;
        };
        if let Some(end) = edits.trim_end.filter(|end| end.is_finite()) {
            let name = clip.name.clone();
            *clip = clip.slice(name, 0.0, end);
        }
        let scale = edits.effective_time_scale();
        if scale != 1.0 {
            *clip = clip.time_scaled(scale);
        }
        let mut notifies = edits.notifies.clone();
        notifies.sort_by(|a, b| a.time.total_cmp(&b.time));
        clip.notifies = notifies;
        let rate = clip.sample_rate;
        let duration = clip.duration;
        for edit in &edits.curves {
            let baked = NamedCurve {
                name: edit.name.clone(),
                curve: curve_tangents::bake_authored(&edit.curve, &edit.handles, rate, duration),
                pre: edit.curve.pre,
                post: edit.curve.post,
            };
            match clip.curves.iter_mut().find(|c| c.name == edit.name) {
                Some(existing) => *existing = baked,
                None => clip.curves.push(baked),
            }
        }
        for edit in &edits.property_tracks {
            let baked = PropertyTrack {
                path: edit.path.clone(),
                curve: curve_tangents::bake_authored(&edit.curve, &edit.handles, rate, duration),
                pre: edit.curve.pre,
                post: edit.curve.post,
            };
            match clip.property_tracks.iter_mut().find(|t| t.path == edit.path) {
                Some(existing) => *existing = baked,
                None => clip.property_tracks.push(baked),
            }
        }
        if let Some(mode) = edits.root_motion {
            match &mut clip.root_motion {
                Some(track) => track.mode = mode,
                None if mode != RootMotionMode::None => {
                    clip.root_motion = Some(RootMotionTrack { joint: 0, mode });
                }
                None => {}
            }
        }
        true
    }

    /// Adds or replaces (by name) this document's sockets on `skeleton`. Sockets on joints the
    /// skeleton lacks are skipped and returned.
    pub fn apply_to_skeleton(&self, skeleton: &mut Skeleton) -> Vec<String> {
        let mut skipped = Vec::new();
        for socket in &self.sockets {
            if skeleton.joint_index(&socket.joint).is_none() {
                skipped.push(socket.name.clone());
                continue;
            }
            match skeleton.sockets.iter_mut().find(|s| s.name == socket.name) {
                Some(existing) => *existing = socket.clone(),
                None => skeleton.sockets.push(socket.clone()),
            }
        }
        skipped
    }
}

/// Runs `steps` until the document reaches [`ANIMEDIT_FORMAT_VERSION`].
///
/// # Errors
///
/// [`AnimEditError::UnknownVersion`] when the chain is incomplete.
pub fn migrate_animedit(
    document: &mut AnimEditDocument,
    steps: &[AnimEditMigration],
) -> Result<u32, AnimEditError> {
    let mut applied = 0;
    while document.format_version < ANIMEDIT_FORMAT_VERSION {
        let Some(step) = steps.iter().find(|s| s.from == document.format_version) else {
            return Err(AnimEditError::UnknownVersion(document.format_version));
        };
        (step.apply)(document).map_err(|e| {
            AnimEditError::Invalid(format!("migration {}→{} failed: {e}", step.from, step.from + 1))
        })?;
        document.format_version = step.from + 1;
        applied += 1;
    }
    if document.format_version > ANIMEDIT_FORMAT_VERSION {
        return Err(AnimEditError::UnknownVersion(document.format_version));
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{CurveKey, CurveKeyKind};
    use crate::skeleton::LocalBind;

    fn sample() -> AnimEditDocument {
        let mut doc = AnimEditDocument::default();
        doc.sockets.push(SkeletonSocket {
            name: "mouth".into(),
            joint: "head".into(),
            offset: LocalBind::default(),
        });
        doc.ik_chains.push(IkChainDef {
            name: "Leg".into(),
            joints: ["hip".into(), "knee".into(), "foot".into()],
            pole_param: Some("LegPole".into()),
        });
        let walk = doc.clip_mut("Walk");
        walk.notifies.push(Notify {
            time: 0.6,
            name: "Footstep_R".into(),
            payload: None,
            duration: None,
        });
        walk.notifies.push(Notify {
            time: 0.1,
            name: "Footstep_L".into(),
            payload: Some("(volume: 0.8)".into()),
            duration: None,
        });
        walk.curves.push(EditCurve {
            name: "FootPlant_L".into(),
            curve: Curve::from(vec![
                CurveKey::new(0.0, 1.0, CurveKeyKind::Linear),
                CurveKey::new(0.5, 0.0, CurveKeyKind::Linear),
            ]),
            handles: Vec::new(),
        });
        walk.property_tracks.push(EditPropertyTrack {
            path: "Transform.translation.y".into(),
            curve: Curve::from(vec![CurveKey::new(0.0, 0.25, CurveKeyKind::Constant)]),
            handles: Vec::new(),
        });
        walk.root_motion = Some(RootMotionMode::XZ);
        doc
    }

    #[test]
    fn round_trips_and_rejects_newer_versions() {
        let doc = sample();
        let text = doc.to_ron_string().expect("write");
        assert!(text.contains("format_version: 3"));
        let back = AnimEditDocument::from_ron_str(&text).expect("parse");
        assert_eq!(back, doc);
        let newer = text.replace("format_version: 3", "format_version: 7");
        assert!(matches!(
            AnimEditDocument::from_ron_str(&newer),
            Err(AnimEditError::UnknownVersion(7))
        ));
        assert!(AnimEditDocument::from_ron_str("(nonsense").is_err());
    }

    #[test]
    fn migration_chain_runs_and_reports_gaps() {
        let mut doc = sample();
        doc.format_version = 0;
        // A caller step 0 → 1 chains into the built-in steps up to the current version.
        let mut steps = vec![AnimEditMigration {
            from: 0,
            apply: |d| {
                d.ik_chains.clear();
                Ok(())
            },
        }];
        steps.extend_from_slice(animedit_migrations());
        assert_eq!(
            migrate_animedit(&mut doc, &steps).expect("migrates"),
            ANIMEDIT_FORMAT_VERSION
        );
        assert!(doc.ik_chains.is_empty());
        assert_eq!(doc.format_version, ANIMEDIT_FORMAT_VERSION);
        let mut gap = sample();
        gap.format_version = 0;
        assert!(matches!(
            migrate_animedit(&mut gap, &[]),
            Err(AnimEditError::UnknownVersion(0))
        ));
    }

    #[test]
    fn applies_to_clips_and_skeletons() {
        let doc = sample();
        let mut clip = AnimationClip::empty("Walk", 1.0);
        assert!(doc.apply_to_clip(&mut clip));
        assert_eq!(clip.notifies.len(), 2);
        assert_eq!(clip.notifies[0].name, "Footstep_L", "sorted by time");
        assert_eq!(clip.curves.len(), 1);
        assert!((clip.curves[0].curve.sample(0.25) - 0.5).abs() < 1e-3);
        assert_eq!(clip.property_tracks[0].curve.sample(0.7), 0.25);
        assert_eq!(
            clip.root_motion.as_ref().map(|r| r.mode),
            Some(RootMotionMode::XZ)
        );
        // Applying twice replaces instead of duplicating.
        assert!(doc.apply_to_clip(&mut clip));
        assert_eq!(clip.curves.len(), 1);
        assert_eq!(clip.property_tracks.len(), 1);
        // Other clips are untouched.
        let mut run = AnimationClip::empty("Run", 1.0);
        assert!(!doc.apply_to_clip(&mut run));

        let mut skeleton = Skeleton::from_local_bind(
            vec!["root".into(), "head".into()],
            vec![None, Some(0)],
            vec![LocalBind::default(); 2],
        )
        .expect("skeleton");
        let mut with_missing = doc.clone();
        with_missing.sockets.push(SkeletonSocket {
            name: "tail_tip".into(),
            joint: "tail".into(),
            offset: LocalBind::default(),
        });
        let skipped = with_missing.apply_to_skeleton(&mut skeleton);
        assert_eq!(skipped, vec!["tail_tip".to_string()]);
        assert_eq!(skeleton.sockets.len(), 1);
        assert_eq!(doc.ik_chain("Leg").map(|c| c.joints[1].as_str()), Some("knee"));
    }

    #[test]
    fn loads_the_published_format_example() {
        let doc = include_str!("../../../docs/formats/animedit-ron.md");
        let start = doc.find("```ron\n").map(|i| i + 7).expect("ron fence");
        let end = doc[start..].find("\n```").map(|i| start + i).expect("fence end");
        let parsed = AnimEditDocument::from_ron_str(&doc[start..end]).expect("example parses");
        assert_eq!(parsed.ik_chains[0].joints[1], "shin_l");
        assert_eq!(parsed.clip("Walk").map(|c| c.notifies.len()), Some(2));
    }

    #[test]
    fn fingerprint_lists_every_struct() {
        let fp = animedit_schema_fingerprint();
        for field in ["ik_chains", "pole_param", "property_tracks", "Cubic", "payload"] {
            assert!(fp.contains(field), "{field} missing from {fp}");
        }
        for field in ["trim_end", "time_scale"] {
            assert!(fp.contains(field), "{field} missing from {fp}");
        }
        assert!(fp.contains("left_weight"), "{fp}");
        assert!(fp.contains("AutoClamped"), "{fp}");
        assert_eq!(animedit_migration_sources(), vec![1, 2]);
    }

    #[test]
    fn v1_files_migrate_through_v3_with_inferred_handles_and_the_same_bake() {
        use crate::curve_tangents::{TangentMode, bake_authored};
        let doc = sample();
        let current = doc.to_ron_string().expect("write");
        assert!(
            !current.contains("trim_end") && !current.contains("time_scale"),
            "unset fields are omitted"
        );
        assert!(!current.contains("handles"), "empty handles are omitted");
        let v1 = current.replace("format_version: 3", "format_version: 1");
        let migrated = AnimEditDocument::from_ron_str(&v1).expect("v1 loads");
        assert_eq!(migrated.format_version, 3);
        let walk = migrated.clip("Walk").expect("walk");
        assert_eq!((walk.trim_end, walk.time_scale), (None, None));
        assert_eq!(
            walk.curves[0].curve,
            doc.clip("Walk").expect("walk").curves[0].curve
        );
        assert!(
            walk.curves[0]
                .handles
                .iter()
                .all(|h| h.mode == TangentMode::Linear)
        );
        assert_eq!(walk.property_tracks[0].handles[0].mode, TangentMode::Constant);
        assert_eq!(
            bake_authored(&walk.curves[0].curve, &walk.curves[0].handles, 30.0, 1.0),
            walk.curves[0].curve.bake(30.0, 1.0)
        );
        assert_eq!(
            bake_authored(
                &walk.property_tracks[0].curve,
                &walk.property_tracks[0].handles,
                30.0,
                1.0
            ),
            walk.property_tracks[0].curve.bake(30.0, 1.0)
        );
        let again = migrated.to_ron_string().expect("rewrite");
        assert!(!again.contains("trim_end") && !again.contains("time_scale"));
        assert_eq!(AnimEditDocument::from_ron_str(&again).expect("reload"), migrated);
    }

    #[test]
    fn v2_curves_migrate_to_v3_with_a_bit_identical_bake() {
        use crate::curve_tangents::{TangentMode, UNWEIGHTED_TANGENT_WEIGHT, bake_authored};
        let mut doc = AnimEditDocument::default();
        let walk = doc.clip_mut("Walk");
        walk.curves.push(EditCurve {
            name: "Hill".into(),
            curve: Curve::from(vec![
                CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
                CurveKey::new(
                    1.0,
                    3.0,
                    CurveKeyKind::Cubic {
                        left_tangent: 0.0,
                        right_tangent: 0.0,
                    },
                ),
                CurveKey::new(
                    2.0,
                    1.0,
                    CurveKeyKind::Cubic {
                        left_tangent: -2.0,
                        right_tangent: -2.0,
                    },
                ),
            ]),
            handles: Vec::new(),
        });
        walk.curves.push(EditCurve {
            name: "Broken".into(),
            curve: Curve::from(vec![
                CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
                CurveKey::new(
                    1.0,
                    1.0,
                    CurveKeyKind::Cubic {
                        left_tangent: 4.0,
                        right_tangent: 4.0,
                    },
                ),
                CurveKey::new(
                    2.0,
                    0.5,
                    CurveKeyKind::Cubic {
                        left_tangent: 1.0,
                        right_tangent: -1.0,
                    },
                ),
            ]),
            handles: Vec::new(),
        });
        let v3 = doc.to_ron_string().expect("write");
        let v2 = v3.replace("format_version: 3", "format_version: 2");
        let migrated = AnimEditDocument::from_ron_str(&v2).expect("v2 loads");
        let hill = &migrated.clip("Walk").expect("walk").curves[0];
        assert_eq!(
            hill.handles.iter().map(|h| h.mode).collect::<Vec<_>>(),
            vec![TangentMode::Linear, TangentMode::AutoClamped, TangentMode::Auto]
        );
        let broken = &migrated.clip("Walk").expect("walk").curves[1];
        assert_eq!(
            broken.handles.iter().map(|h| h.mode).collect::<Vec<_>>(),
            vec![TangentMode::Linear, TangentMode::Aligned, TangentMode::Broken]
        );
        assert!(
            migrated
                .clips
                .iter()
                .flat_map(|c| {
                    c.curves
                        .iter()
                        .flat_map(|e| e.handles.iter())
                        .chain(c.property_tracks.iter().flat_map(|e| e.handles.iter()))
                })
                .all(|h| h.mode != TangentMode::Free)
        );
        for edit in &migrated.clip("Walk").expect("walk").curves {
            assert!(edit.handles.iter().all(|h| {
                h.left_weight.to_bits() == UNWEIGHTED_TANGENT_WEIGHT.to_bits()
                    && h.right_weight.to_bits() == UNWEIGHTED_TANGENT_WEIGHT.to_bits()
            }));
            assert_eq!(
                bake_authored(&edit.curve, &edit.handles, 30.0, 2.0),
                edit.curve.bake(30.0, 2.0)
            );
        }
        let saved = migrated.to_ron_string().expect("save");
        let loaded = AnimEditDocument::from_ron_str(&saved).expect("load");
        let weight = loaded.clip("Walk").expect("walk").curves[0].handles[0].left_weight;
        assert_eq!(weight.to_bits(), UNWEIGHTED_TANGENT_WEIGHT.to_bits());
    }

    fn ramp_clip() -> AnimationClip {
        use crate::clip::{JointTrack, TrackCurve};
        use regia_core::math::{Quat, Vec3};
        let mut clip = AnimationClip::empty("Walk", 2.0);
        clip.tracks.push(JointTrack {
            joint: 0,
            translations: TrackCurve::Animated {
                times: vec![0.0, 1.0, 2.0],
                values: vec![Vec3::ZERO, Vec3::X, Vec3::X * 2.0],
                exact_rotation: false,
            },
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
        clip
    }

    fn x_at(clip: &AnimationClip, time: f32) -> f32 {
        clip.tracks[0].translations.sample(time).x
    }

    #[test]
    fn trim_end_crops_the_imported_clip() {
        let mut doc = AnimEditDocument::default();
        doc.clip_mut("Walk").trim_end = Some(1.0);
        let mut clip = ramp_clip();
        assert!(doc.apply_to_clip(&mut clip));
        assert!((clip.duration - 1.0).abs() < 1e-6, "{}", clip.duration);
        assert!(
            (x_at(&clip, 1.0) - 1.0).abs() < 1e-5,
            "the crop holds the key at its end"
        );
        assert!(
            (x_at(&clip, 0.5) - 0.5).abs() < 1e-5,
            "the kept part is not retimed"
        );
        // A crop past the import's end is clamped to it.
        doc.clip_mut("Walk").trim_end = Some(9.0);
        let mut long = ramp_clip();
        doc.apply_to_clip(&mut long);
        assert!((long.duration - 2.0).abs() < 1e-6);
        assert!((doc.clip("Walk").expect("walk").edited_duration(2.0) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn time_scale_stretches_after_the_crop() {
        let mut doc = AnimEditDocument::default();
        let walk = doc.clip_mut("Walk");
        walk.trim_end = Some(1.0);
        walk.time_scale = Some(2.0);
        walk.notifies.push(Notify {
            time: 1.5,
            name: "Late".into(),
            payload: None,
            duration: None,
        });
        walk.curves.push(EditCurve {
            name: "Ramp".into(),
            curve: Curve::from(vec![
                CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
                CurveKey::new(2.0, 1.0, CurveKeyKind::Linear),
            ]),
            handles: Vec::new(),
        });
        assert!((doc.clip("Walk").expect("walk").edited_duration(2.0) - 2.0).abs() < 1e-6);
        let mut clip = ramp_clip();
        assert!(doc.apply_to_clip(&mut clip));
        assert!(
            (clip.duration - 2.0).abs() < 1e-6,
            "1 s crop played twice as long"
        );
        assert!((x_at(&clip, 2.0) - 1.0).abs() < 1e-5);
        assert!((x_at(&clip, 1.0) - 0.5).abs() < 1e-5, "keys are retimed");
        // Authored data is in the edited clip's time: the notify and the curve keep their times.
        assert_eq!(clip.notifies[0].time, 1.5);
        assert!((clip.curves[0].curve.sample(1.0) - 0.5).abs() < 1e-3);
    }

    #[test]
    fn invalid_crop_and_stretch_values_are_ignored() {
        let mut doc = AnimEditDocument::default();
        let walk = doc.clip_mut("Walk");
        walk.trim_end = Some(f32::NAN);
        walk.time_scale = Some(-3.0);
        assert_eq!(walk.effective_time_scale(), 1.0);
        let mut clip = ramp_clip();
        assert!(doc.apply_to_clip(&mut clip));
        assert!((clip.duration - 2.0).abs() < 1e-6);
        assert!((x_at(&clip, 2.0) - 2.0).abs() < 1e-5);
        doc.clip_mut("Walk").time_scale = Some(f32::INFINITY);
        let mut again = ramp_clip();
        doc.apply_to_clip(&mut again);
        assert!((again.duration - 2.0).abs() < 1e-6);
    }

    #[test]
    fn resize_end_crops_or_stretches_the_edited_clip() {
        let mut walk = ClipEdits::default();
        // A plain resize crops: 2 s import, end moved to 1.5 s.
        walk.resize_end(2.0, 1.5, false);
        assert_eq!((walk.trim_end, walk.time_scale), (Some(1.5), None));
        assert!((walk.edited_duration(2.0) - 1.5).abs() < 1e-6);
        // A stretch keeps the crop: 1.5 s played over 3 s is a scale of 2.
        walk.resize_end(2.0, 3.0, true);
        assert_eq!(walk.trim_end, Some(1.5));
        assert!((walk.effective_time_scale() - 2.0).abs() < 1e-6);
        assert!((walk.edited_duration(2.0) - 3.0).abs() < 1e-5);
        // A crop under a stretch is in edited time: end 2 s at scale 2 keeps 1 s of the import.
        walk.resize_end(2.0, 2.0, false);
        assert!((walk.trim_end.expect("crop") - 1.0).abs() < 1e-6);
        assert!((walk.edited_duration(2.0) - 2.0).abs() < 1e-6);
        // Dragging past the import's end restores it and clears the crop.
        walk.resize_end(2.0, 99.0, false);
        assert_eq!(walk.trim_end, None);
        // Stretching back to the cropped length clears the scale.
        walk.resize_end(2.0, 2.0, true);
        assert_eq!(walk.time_scale, None);
        // Clamps: a tiny end holds the minimum length; a huge stretch holds the maximum scale.
        walk.resize_end(2.0, -5.0, false);
        assert!((walk.edited_duration(2.0) - MIN_CLIP_LENGTH).abs() < 1e-6);
        walk.resize_end(2.0, 1.0e6, true);
        assert_eq!(walk.time_scale, Some(MAX_TIME_SCALE));
        // Non-finite input changes nothing.
        let before = walk.clone();
        walk.resize_end(2.0, f32::NAN, true);
        walk.resize_end(f32::INFINITY, 1.0, false);
        assert_eq!(walk, before);
    }
}
