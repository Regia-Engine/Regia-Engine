# Motion synthesis: compose a clip from the motion database

Motion synthesis composes a new clip from the project's own motion database (the one motion matching uses,
[Motion matching](motion-matching.md)). You give a root path (timed points on the ground), optional key poses
("this crouch frame at 4 s", "any frame tagged `crouch` at 6 s") and a seed; Regia searches the database and writes a
clip that follows the path, plus a report that measures how well it did. There is no neural model and no network: the
same database, request and seed always give the same clip, byte for byte. Decision: ADR-10991. Guide topic:
`agent.guide {"topic": "motion-synthesis"}`.

## Request

```json
{"method": "anim.synthesize_preview", "params": {
  "database": "anim/hero.motiondb.ron",
  "path": [ { "t": 0, "position": [0, 0] },
            { "t": 5, "position": [0, 7.5] },
            { "t": 10, "position": [7.5, 7.5], "facing": 1.5708 } ],
  "poses": [ { "t": 4, "clip": "crouch_walk", "frame": 10 }, { "t": 8, "tag": "crouch" } ],
  "seed": 7,
  "settings": { "beam_width": 8 } }}
```

- `database`: the asset path of a motion database the app has registered, or one the asset server can load with its
  skeleton and clips (the same paths as `anim.motion_match_database`). A database built without its clips cannot be
  synthesized from (`database_not_playable`).
- `path`: at least two points `{ t, position: [x, z], facing? }`. The first point is at `t = 0` and times strictly
  increase; the clip lasts until the last point. `position` is the root's ground position in meters (world `x`, `z`);
  `facing` is an optional yaw in radians (0 faces `+Z`, positive turns toward `+X`).
- `path_track`: instead of `path`, `{ sequence, track }` takes the path from a sequencer track (see
  [The sequencer's path track](#the-sequencers-path-track)).
- `poses`: optional key poses, either `{ t, clip, frame }` (a database clip by name and a frame inside it, counted
  from 0 at the database's sample rate) or `{ t, tag }` (any frame with that database tag).
- `seed`: breaks exact cost ties (default 0). A different seed may pick a different clip of the same cost.
- `settings`: optional; see [Settings](#settings).
- `name`: the clip's name, 1 to 128 characters of `a-z A-Z 0-9 _ - .` (default `synth`).

`anim.synthesize` takes the same parameters plus `output` (a project-relative `.cooked` path, default
`anim/synth/<name>.cooked`) and answers at once with a job id:

```json
{"method": "anim.synthesize", "params": {
  "database": "anim/hero.motiondb.ron",
  "name": "l_walk",
  "path": [ { "t": 0, "position": [0, 0] },
            { "t": 5, "position": [0, 7.5] },
            { "t": 10, "position": [7.5, 7.5] } ] }}
→ { "job": "anim_synth:3", "output": "anim/synth/l_walk.cooked" }
```

Poll `agent.job_status { job }` for `progress` and, when `state` is `done`, the `result`: everything the preview
answers (below) plus `output`, `bytes` and `written: true`. `agent.job_cancel { job }` stops it at the next decision
point; nothing is written. The clip is a lossless cooked clip (the format `regia cook` writes for a clip), written to
a temporary file and renamed into place. It plays in object space like the database's clips: the root motion is in
the root joint's tracks.

## Report

```json
→ { "database": "anim/hero.motiondb.ron", "name": "synth", "seed": 7, "settings": { ... },
    "report": { "duration": 10.0, "frames": 301, "sample_rate": 30.0,
                "max_path_error": 0.0, "max_search_path_error": 0.41, "mean_search_path_error": 0.17,
                "max_facing_error": 0.0, "contacts": 34, "foot_skate_mean_cm": 0.0, "foot_skate_max_cm": 0.0,
                "transitions": 5,
                "transition_list": [ { "time": 0.0, "from_clip": null, "to_clip": "walk", "to_time": 0.5, "pose_cost": 0.0 }, ... ],
                "cost": 3.2, "median_pose_nn": 0.21, "pose_threshold": 1.26, "top_speed": 4.0,
                "key_poses": [ { "time": 4.0, "target": "crouch_walk#10", "pose_distance": 0.01, "tag_present": null, "reached": true } ],
                "states_expanded": 4120 },
    "clip": { "name": "synth", "duration": 10.0, "sample_rate": 30.0, "tracks": 24 },
    "root_samples": [ [0.0, 0.0, 0.0], [0.5, 0.0, 0.75], ... ], "written": false }
```

- `max_path_error`: the largest distance, in meters, between the root and a path point at the point's time in the
  written clip. The root warp makes it zero up to float rounding.
- `max_search_path_error` and `mean_search_path_error`: the same before the warp, so how closely the database's own
  motion followed the path. A large value means the database lacks the speed or the turn the path asks for; the
  warp then stretches the motion and the feet need more correction.
- `max_facing_error`: at the points that give a `facing`, radians.
- `contacts`, `foot_skate_mean_cm`, `foot_skate_max_cm`: every run of at least two planted frames of a foot (the
  database's contact labels, or labels derived from its foot features when it has none) is a contact; its slide is
  the largest ground distance the foot moves from where the contact started. The mean and the largest, in
  centimeters.
- `transitions`: jumps after the first pick; `transition_list` has every pick with the pose part of its cost.
- `median_pose_nn`: the database's median nearest-neighbor pose distance (below). `pose_threshold`: the largest pose
  cost a jump may have.
- `key_poses[i].pose_distance`: the pose distance at the key pose's time between the written clip and the target
  frame (for a tag: the nearest frame with the tag). `reached` is true when a frame target's distance is zero or below
  `median_pose_nn` (or the database's median jump cost when `median_pose_nn` is zero), or when a tag target's frame
  carries the tag.

**Pose distance.** The written clip is rebuilt into features with the database's schema and normalized with the
database's statistics; the pose distance is the squared distance over the pose groups only (root velocity, foot
positions and velocities, extra pose joints), not the path groups. `median_pose_nn` is the median, over every frame
(or 256 evenly spaced frames of a larger database), of the pose distance to the nearest frame outside a quarter
second of it in the same clip.

## How it works

1. **Check.** The path and the poses are validated, then every path segment's speed is compared with the database's
   top clip speed. A segment faster than the top speed times `1 + speed_margin` is refused with `[synth_infeasible]`; the
   message names the segment (from point `i` to point `i + 1`), its speed and the top speed. Slow the path down there
   or add a faster clip to the database.
2. **Search.** An offline motion-matching run on a timeline at the database's sample rate. Every
   `decision_interval` seconds each state of a beam (`beam_width` states) either keeps playing or jumps to one of the
   `candidates` cheapest frames for a query made of the playing pose and the path ahead (the trajectory groups).
   Within `key_pose_lookahead` seconds of a key pose, frames that arrive at the target exactly on time (and frames
   with a requested tag) are offered too. A jump is allowed only where its pose cost is at most `pose_threshold`
   median distances; key-pose arrivals are exempt and pay their pose cost. Each child plays forward to the next
   decision, adding the squared ground and facing error against the path, its jump cost and any key-pose distance.
   The beam keeps the cheapest children, at most one per database frame; while a key pose is pending within the
   lookahead, half the beam is kept for the cheapest states that reach it on time by playing on, and a key pose shown
   less than `blend_time` after a jump pays for the part of the blend still running. The cheapest final state wins.
3. **Post.** The chosen frames are sampled, every jump is blended with the existing inertialization, and the root's
   ground motion is integrated from the clips' root motion. Poses are then evaluated on a timeline containing every
   database sample time and every path point time, warped so the facing at every faced path point and the ground
   position at every path point are exact, and finally each planted foot is pinned where it touched down (including
   interior path times inside a planted span) and released over `foot_release` seconds (two-bone IK on a leg chain, a
   direct foot offset when the foot hangs from the root). Foot-slide measurement checks both the sample grid and any
   off-grid track keys falling inside a planted span.

## From the command line

```text
regia anim synth <project> --database anim/hero.motiondb.ron --request walk.json [--out anim/synth/walk.cooked] [--preview] [--json]
```

The database is rebuilt from its `.motiondb.ron` with the skeleton and clips from the project's cooked cache (the
inputs `regia cook` uses: cook the glTF files first; the cook's codes such as `motiondb_unknown_clip` pass through).
`--request` is a JSON file with the parameters of `anim.synthesize_preview` (`path` or `path_track`, `poses`, `seed`,
`settings`, `name`; `database` comes from the flag). Without `--preview` the clip is written (default
`anim/synth/<name>.cooked`, temporary file then rename). It prints the report (`--json` for the same report object
the agent answers) and exits 0; a refusal exits non-zero with its reason code in brackets.

## The sequencer's path track

A path track is an ordinary `.seq.ron` Vec3 track whose property is `anim.synth_path` (a Vec3 track on
`transform.position` works too): key the character's ground path in the sequencer as you would key a position, then
pass `path_track: { sequence: "cine/intro.seq.ron", track: "hero_path" }` instead of `path`. The track's `x` and `z`
are sampled at every key and every quarter second between the first and the last key, with the eases and tangents
the sequencer plays, and shifted so the first key is the clip's time 0; the answer's `path_offset` is the sequence
time of that first key (place the written clip's section there). The format does not change: any Vec3 track may name
any property. A missing file, a sequence that does not parse, a missing track, a track that is not Vec3 or names
another property, or a track without keys is `[synth_path_track]`.

```json
{"method": "anim.synthesize", "params": { "database": "anim/hero.motiondb.ron",
  "path_track": { "sequence": "cine/intro.seq.ron", "track": "hero_path" }, "name": "intro_hero" }}
```

Path-track sampling is bounded before synthesis: a track may cover at most 600 seconds
and produce at most 4096 path points, including its original keys and quarter-second samples.
Tracks that exceed either limit return `synth_path_track`. Sampling subtracts the first key time before
evaluating the channel, so large sequence offsets retain quarter-second precision.

## Settings

| Setting | Default | Meaning |
|---|---|---|
| `beam_width` | 8 | States kept per decision point (1 to 32). |
| `candidates` | 6 | Jump candidates searched per state and decision (1 to 32). |
| `decision_interval` | 0.2 | Seconds between decision points (at least one database frame). |
| `transition_cost` | 0.05 | Fixed cost of every jump. |
| `transition_pose_weight` | 0.05 | Cost per median pose distance of a jump's pose cost. |
| `pose_threshold` | 6 | A jump's pose cost may be at most this many median pose distances. |
| `position_weight` | 4 | Cost per square meter of ground error per second. |
| `facing_weight` | 1 | Cost per square radian of facing error per second. |
| `key_pose_weight` | 10 | Cost per median pose distance of a key pose's distance (a missed tag costs 4 of these). |
| `key_pose_lookahead` | 1.5 | Seconds before a key pose during which arrival candidates are offered. |
| `lookahead_weight` | 0.25 | Weight of the path-ahead term at each decision. |
| `blend_time` | 0.25 | Seconds an inertialized jump blends over. |
| `foot_lock` | true | Pin planted feet. |
| `foot_release` | 0.1 | Seconds a released foot takes to return to the animated pose. |
| `speed_margin` | 0.1 | Fraction above the top clip speed a segment may ask for before it is infeasible. |

Every number must be finite and inside its range; anything else is `[synth_bad_request]`.

## Verify a synthesized clip

1. Run `anim.synthesize_preview` with the path. Check `report.max_path_error` (at most a few millimeters) and
   `report.max_search_path_error` (how much the warp had to fix; under about a meter for a path the database can
   walk).
2. Check `report.foot_skate_mean_cm` (at most 1 cm with `foot_lock`) and `report.transitions` (a jump every
   decision means the database is thin for this path; raise `transition_cost`).
3. For every key pose check `reached`.
4. Run `anim.synthesize` and wait for the job; load the written clip and play it (a sequencer clip track or an
   animator), and compare frames by eye with `seeing.screenshot`.
5. Run it twice with the same seed: the two files are identical.

The numeric proof is `crates/regia_animation/tests/motion_synthesis.rs`:

- `synth_hits_path_points`: a 10 s L-shaped path; the root is within 5 cm of every path point at its time;
- `synth_key_pose_reached`: a crouch frame at 4 s; the pose distance at 4 s is below the median nearest-neighbor
  distance;
- `synth_foot_skate_bound`: the mean foot slide per contact is at most 1 cm (and larger without the lock);
- `synth_deterministic`: two runs give byte-identical clip files;
- `synth_infeasible_reported`: a path faster than the database's top speed returns `synth_infeasible` with the
  segment index.

## Errors

Every refusal is `F0002` with a bracketed reason at the start of the message (a failed job reports the same reason in
`error.reason`):

- `[bad_params]`: a parameter has the wrong shape (a missing `database` or `path`, a point without `t` or
  `position`, a key pose that is neither `{ t, clip, frame }` nor `{ t, tag }`, an unknown setting, a bad `name` or
  `seed`).
- `[unknown_database]`: no database is registered at that path and the asset server cannot load one (or the app has
  no asset server). The asset loader's own codes (`corrupt_database`, `unsupported_version`, `missing_dependency`,
  `database_unreadable`) pass through.
- `[database_not_playable]`: the database has no skeleton or clips.
- `[synth_path_track]`: the `path_track` sequence or track cannot be used (see above).
- `[bad_path]` (`anim.synthesize`): `output` is not a project-relative `.cooked` path inside the project.
- `[synth_bad_request]`: a setting is out of range, too many path points (4096) or key poses (256), a key pose
  lies outside the path's duration, or `duration * sample_rate` (or the trajectory horizon) exceeds the 72,001-frame
  synthesis budget (`SYNTH_MAX_FRAMES`).
- `[synth_bad_path]`: a path point is not finite, the first is not at time 0, or times do not strictly increase; the
  message names the point.
- `[synth_unknown_clip]`, `[synth_bad_frame]`, `[synth_unknown_tag]`: a key pose names a clip the database lacks, a
  frame past its clip, or a tag no target frame carries.
- `[synth_infeasible]`: a path segment is faster than the database can move (see above).
- `[synth_source_mismatch]`: the database's clips or skeleton do not match it (a database registered with the wrong
  clips).
- `[synth_write_failed]`: the clip could not be encoded or written (job only).
- `[synth_cancelled]`: the job was cancelled (the job's state is `cancelled`).
- `[synth_measure_failed]`: the written clip could not be rebuilt into features for the report.

## Not yet

Phase B sequencer path-track authoring — the dedicated timeline path-track lane UI, `speed_profile`,
the project-editable typed verb table (`walk`, `run`, `crouch`, `turn`, and custom verbs mapped to
tags), and the saved `.synth.ron` constraint asset — is now implemented in
[Sequence path-track authoring](kib-sequence-path-authoring.md) (ADR-15747). Parented-root
interpolation across moving parents (ADR-10991) remains out of scope.
