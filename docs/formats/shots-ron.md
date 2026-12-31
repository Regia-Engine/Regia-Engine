# .shots.ron: shot sequences and camera paths (v4)

Spec: `docs/specs/23-agent-native.md` (agent surface), `docs/specs/12-assets.md` § 4a (versioning).
Code: `regia_framework::shots` (`ShotSequence`). Example: [`shots.example.ron`](shots.example.ron).
Guide: `book/agents/camera-paths.md`.

A `.shots.ron` is a list of shots played back to back. Each shot is a camera move with its own clock,
starting at zero: a position path, a look-at rule, and tracks for field of view, roll and depth of
field, plus a fade in and out. The boundary between two shots is a hard cut. Everything is plain keyed
data (seconds, metres, degrees, f-stops), so a hand-written file, an agent and a later editor panel
edit the same thing. The engine writes version **4** (`SHOT_SEQUENCE_FORMAT_VERSION`): v2 adds the optional
`rotation` track, v3 lets path and look-at keys pass a shot's end (ADR-8640), v4 lets scalar and rotation keys
do the same and adds alternate takes (ADR-14432). A newer version is rejected before the body is parsed. The
loader runs the migration chain on older files; every step changes only the version, and validation runs after
the chain. The shape is hashed by `cargo xtask check-formats`; `regia upgrade-project` lists the format.
Re-saving an unchanged file is byte-identical (`ShotSequence::to_ron`).

**Versions 1 and 2 keep loading through the alpha.** So does version 3. A project does not have to rewrite its
older `.shots.ron` files: they load and play as they are, and the file on disk changes only when it is saved
again or `regia upgrade-project` runs.

## Schema

```
ShotSequence {
    version: u32,                    // 4
    name: String = "",
    fps: f32 = 30.0,                 // authoring rate; only converts frame numbers to seconds
    shots: [Shot],                   // at least one
}
Shot {
    name: String,                    // unique, non-empty
    duration: f32,                   // seconds, > 0
    camera: ShotCamera,
    fade_in: f32 = 0.0,              // seconds from fade_color to the picture
    fade_out: f32 = 0.0,             // seconds from the picture to fade_color; fade_in + fade_out <= duration
    fade_color: (f32, f32, f32) = (0, 0, 0),    // linear RGB, 0..=1
    takes: [ShotTake] = [],          // v4; alternate cameras for this shot; left out of the file when empty
    active_take: Option<String> = None,         // v4; name of the take that plays; None = `camera`
}
ShotTake {                           // v4
    name: String,                    // unique within the shot, non-empty
    duration: Option<f32> = None,    // seconds, > 0; None = the shot's duration
    camera: ShotCamera,
}
ShotCamera {
    path: CameraPath,
    fov: Track = [],                 // vertical degrees, 1..=170; empty = 45
    roll: Track = [],                // degrees about the view axis; empty = 0
    dof: Option<DepthOfFieldTracks> = None,
    rotation: [RotationKey] = [],    // v2; empty = orientation from path.look_at
}
RotationKey {
    time: f32,                       // >= 0, strictly increasing; may pass duration (v4)
    rotation: (f32, f32, f32, f32),  // quaternion (x, y, z, w), non-zero, normalized on use
    ease: Linear | Step | Smooth = Linear,
}
CameraPath {
    interp: Linear | CatmullRom | Step = CatmullRom,
    keys: [PathKey],                 // at least one, times >= 0 and strictly increasing (may pass duration, below)
    look_at: Heading | Point((x, y, z)) | Track([PathKey]) = Heading,   // Track keys: as path.keys
}
PathKey { time: f32, position: (f32, f32, f32) }
                                     // a path or look_at key may sit past the shot's duration (ADR-8640): a
                                     // shortened CatmullRom path keeps its tail keys as control keys; the
                                     // shot's clock never reaches them.
Track = [ScalarKey]                  // times >= 0 and strictly increasing; may pass duration (v4)
ScalarKey { time: f32, value: f32, ease: Linear | Step | Smooth = Linear }
DepthOfFieldTracks {
    focus_distance: Track = [],      // metres, > 0; empty = 10; ignored when focus_on_target
    aperture: Track = [],            // f-stops, 0.1..=128; empty = 2.8
    focus_on_target: bool = false,   // focus distance = eye-to-target distance
    bokeh: bool = false,             // hexagonal bokeh instead of a Gaussian blur
}
```

`Option` fields are written `Some((...))` or `None`. Times are seconds since the start of the *shot*.

## Meaning

- **Position.** `Linear` joins the keys with straight segments; `Step` holds each key until the next;
  `CatmullRom` is a smooth curve through every key (centripetal parameterization, so it cannot loop or
  cusp; the first and last segments mirror their end keys). Time maps linearly onto each segment, so
  speed changes at keys unless they are evenly spaced along the curve. Before the first key and after the
  last, the camera holds the end positions.
- **Look-at.** `Heading` looks along the direction of travel (a ±1/120 s difference of the path; a still
  path falls back to first-to-last key, then to -Z). `Point` is a fixed world point. `Track` is a moving
  target interpolated like the path.
- **Orientation.** The camera looks down -Z with +Y up, as every Regia Engine camera. Looking straight up or
  down, or at its own eye, picks a fixed frame instead of failing. Positive `roll` rolls the camera
  clockwise as seen from behind it.
- **Rotation keys (v2).** With a non-empty `rotation`, the keyed orientation replaces the look-at rule for
  the camera's rotation. Between two keys the orientation is a spherical linear interpolation along the
  shortest arc (`q` and `-q` are the same orientation); `Smooth` smoothsteps the parameter, `Step` holds
  the earlier key. Before the first key and after the last it holds. `roll` is applied on top, about the
  keyed view axis. `look_at` still gives `ShotSample::target` and the `focus_on_target` distance, so keep
  it pointing at the subject when using depth of field. Empty (the default) keeps the v1 behavior.
- **Tracks.** Hold the first value before the first key and the last value after the last. `ease` on a
  key shapes the segment that starts at it; `Step` holds that key's value.
- **Tail keys.** A key past the shot's end is a control key: the shot's clock never reaches it, but it still
  shapes the segment that crosses the end. Shortening a shot therefore leaves the motion before the cut as it
  was. Path and look-at keys may do this since v3, scalar and rotation keys since v4.
- **Takes (v4).** `takes` holds alternate cameras for a shot. When `active_take` names one, the shot plays that
  take's `camera`, and its `duration` if it has one; otherwise the shot plays its own `camera` and `duration`.
  Fades belong to the shot and apply to whichever take plays.
- **Cuts.** Shot *k* covers `[start, start + duration)`, with the active take's duration if it sets one. A time exactly on a boundary belongs to the shot
  that starts there. The end of the sequence holds the last frame of the last shot. A time outside the
  sequence is clamped into it; a non-finite time reads as 0.
- **Fades.** Opacity of `fade_color` over the finished frame: 1 at the start of a shot with `fade_in`,
  falling linearly to 0 at `fade_in`; rising from 0 at `duration - fade_out` to 1 at the end. A fade
  through black across a cut is `fade_out` on the shot before and `fade_in` on the shot after. The engine
  reports the opacity (`ShotSample::fade`) and draws it: the compositor's fade layer blends `fade_color`
  over the finished frame, above the UI, in windows, in screenshots with `window_layers` and in
  render-out frames (ADR-1522).

## Validation

`ShotSequence::validate` (run by `from_ron` and by every agent call that takes a sequence) rejects: no
shots, empty or duplicate names, non-positive or non-finite durations, an empty path, key times that are
unsorted, repeated, negative or non-finite, path or look-at positions that are non-finite or farther than
1e12 m, lens values outside their ranges, rotation keys that have a zero or non-finite quaternion, fades longer
than the shot's own `duration`, `fade_color` outside 0..=1, and `fps` outside (0, 1000]. Every take's camera is
checked the same way, active or not; a take with an empty or duplicate name or a non-positive duration, and an
`active_take` that names no take, are rejected too. Each message names the shot (`shot/take` for a take's
camera) and the field.

## Versions

| Version | Change | Migration |
| --- | --- | --- |
| 1 | First version. | — |
| 2 | Optional `rotation` track per shot. | v1 → v2: the number only. |
| 3 | Path and look-at keys may pass the shot's end (tail control keys of a shortened Catmull-Rom shot, ADR-8640). Same shape. | v2 → v3: the number only (`regia upgrade-project` loads and re-saves; a second run changes nothing). |
| 4 | Scalar (`fov`, `roll`, `dof`) and rotation keys may pass the shot's end; optional `takes` and `active_take` per shot (ADR-14432). | v3 → v4: the number only. |

An older build refuses a newer file by its version, never by a key time or an unknown field: a build that
supports version 3 answers `shot sequence version 4 is newer than supported version 3; upgrade the engine`.

The corpus in `crates/regia_agent/tests/fixtures/format-corpus/shots/` has one file per version:
`v1.shots.ron`, `v2.ron`, `v3.shots.ron` (a Catmull-Rom path key and a look-at key past the shot's end) and
`v4.shots.ron` (scalar and rotation tail keys, and a take). `every_corpus_fixture_migrates_round_trips_and_refuses_the_future`
in `crates/regia_agent/tests/format_corpus.rs` loads each one with the engine's loader and checks that it comes
out at the current version and re-saves unchanged; `cargo xtask check-formats` fails if a version has no fixture.

## Changing the format

A change to the shape needs a version bump and a migrator (`book/changing-a-content-format.md`): bump
`SHOT_SEQUENCE_FORMAT_VERSION`, add the `VersionStep` in `shot_sequence_migrations()` and a migrator in
`regia upgrade-project`, add a corpus fixture for the new version, then `cargo xtask check-formats --update`.
