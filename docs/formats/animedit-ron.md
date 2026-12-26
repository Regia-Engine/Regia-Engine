# `.animedit.ron` — animation authoring sidecar (format v3)

Loader: `regia_animation::authoring::AnimEditDocument::from_ron_str`. Written by the editor's
Clip and Skeleton panels (and `editor.anim_clip` / `editor.anim_skeleton`) next to the rig's
source: `Fox.glb` → `Fox.glb.animedit.ron`. Frozen like every content format
(`docs/specs/12-assets.md` § 4a): the loader peeks `format_version`, rejects newer versions, runs
the registered migrators (1 → 2 and 2 → 3, below), and `cargo xtask check-formats` hashes the serde shape
(`animedit` in `docs/formats/format-hashes.ron`). `regia upgrade-project` knows the suffix.

```ron
(
    format_version: 3,
    // Added or replaced by name on the imported skeleton (joint must exist).
    sockets: [
        (name: "weapon", joint: "hand_r",
         offset: (translation: (0.0, -0.05, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
    ],
    // Two-bone chains for the graph's TwoBoneIK nodes: [root, mid, tip], each the parent of the next.
    ik_chains: [
        (name: "LegL", joints: ("thigh_l", "shin_l", "foot_l"), pole_param: Some("LegLPole")),
    ],
    clips: [
        (
            clip: "Walk",
            // Replaces the imported clip's notifies (the editor copies them in on the first edit).
            notifies: [
                (time: 0.25, name: "Footstep_L", payload: None),
                (time: 0.75, name: "Footstep_R", payload: Some("(volume: 0.8)")),
            ],
            // Named float curves; baked to linear keys at the clip's sample rate plus every key.
            curves: [
                (name: "FootPlant_L", curve: (keys: [
                    (location: 0.0, value: 1.0, kind: Cubic(left_tangent: 0.0, right_tangent: 0.0)),
                    (location: 0.5, value: 0.0, kind: Linear),
                ])),
            ],
            // Property tracks by reflected path (non-skeletal animation).
            property_tracks: [],
            // Root-motion extraction override: None | XZ | XYZ | Yaw (None = keep the import's).
            root_motion: Some(XZ),
            // v2: plays only the first 0.9 s of the import (end crop, imported-clip seconds) ...
            trim_end: Some(0.9),
            // ... stretched to 1.25 times as long. Both are optional and omitted when unset.
            time_scale: Some(1.25),
        ),
    ],
)
```

**Crop and stretch (v2).** `trim_end` and `time_scale` are what dragging the end of a clip in the
editor's Clip panel writes (ADR-12509): a plain drag crops (`trim_end`, in the imported clip's
seconds, clamped to its length), an Alt-drag stretches (`time_scale`; 2.0 plays the cropped clip at
half speed over twice its length). `apply_to_clip` crops the imported clip first, then stretches it
(`AnimationClip::time_scaled`: every joint, morph, curve, notify and node-track time is multiplied
by the factor, cubic node-track tangents divided by it), and only then applies the notifies, curves
and property tracks, which are authored in the edited clip's time. The edited length is
`min(trim_end, imported length) × time_scale` (`ClipEdits::edited_duration`). A non-finite crop,
and a non-finite or non-positive stretch, are ignored.

**Migration 1 → 2.** Renumbers only: both fields are optional (`None` when absent) and are omitted
when unset, so a v1 file loads with no crop and no stretch and re-saves byte-identical apart from
`format_version`.

**Tangent handles (v3, ADR-15570).** Each curve and property track may carry `handles`, one entry
per key, omitted when the list is empty. An entry is `(mode: Auto | AutoClamped | Linear |
Constant | Free | Aligned | Broken, left_weight: 0.33333334, right_weight: 0.33333334)`. Weights
are fractions of the span to the neighbor, in `0..=1`. The value `1/3` is the unweighted Hermite
handle. An empty list means each key follows its `kind`. The runtime clip is still baked to
linear samples. **Migration 2 → 3** fills an empty handle list from the stored slopes (equal
slopes `Aligned`, unequal `Broken`, a slope that matches the automatic formula `Auto` or
`AutoClamped`, linear and constant keys keep those modes) and sets both weights to `1/3`. It
never writes `Free`. The bake of a migrated curve matches the v2 bake bit for bit. A v3 file
that already has handles, or that omits them, is not inferred again.

Curve key kinds: `Constant` (hold until the next key), `Linear`, `Cubic(left_tangent,
right_tangent)` — Hermite with slopes in value per second (a cubic key into a constant or linear
key arrives with slope 0). Applying: `AnimEditDocument::apply_to_clip` (crop and stretch first; notifies replaced and
sorted; curves and property tracks added or replaced by name/path; root-motion mode set, adding a
root-joint track for a clip without one) and `apply_to_skeleton` (sockets on unknown joints are
skipped and reported).

The editor also writes `<graph>.animgraph.layout.ron` next to each graph: canvas positions keyed
by runtime node path (`root/inner/state:Idle`; state boxes as `…/state:Idle@state`). It is
editor-only, unversioned beyond `format_version: 1`, and safe to delete (nodes are re-laid out).
