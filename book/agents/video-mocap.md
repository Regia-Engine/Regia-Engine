# Video motion capture (`assets.video_mocap_import`)

The editor turns a video of one moving person into an ordinary animation clip for your character. It works from
**body points**: the pixel positions of 17 places on the body (nose, shoulders, wrists, ankles and so on) in each
frame. The points come from one of three places:

- a **keypoint file** (`.keypoints.json`) that any pose detector can write. The format is in
  `docs/formats/mocap-keypoints.md`;
- the **sample**, a walk that ships with the engine, so you can try the import without a file;
- a **detector** that the editor runs on the video itself. It needs a build with the feature `mocap_detector` and a
  weight file (see [The built-in detector](#the-built-in-detector)).

Everything runs on this computer. The video and the points are not uploaded anywhere.

The same import is in the editor under Animation ▸ Retarget ▸ **Import video capture…**, with the video, the points
and the result side by side. See [the retarget panel](../user-guide/editor-guide/retarget.md#import-a-video-capture).

## What to film

- One fixed camera. The import does not follow a moving or zooming camera.
- A flat floor, with the whole body in the picture. Feet that are out of the picture cannot be planted.
- One performer, or several who can be told apart. The import follows one of them.
- Give the performer's `height`. One camera cannot tell a tall person far away from a short one nearby, so the height
  sets the size of the whole motion.

Faces, fingers, several cameras and live capture are not supported.

## Try it

This previews the sample walk on the demo character. Without `out_dir` nothing is written.

```json
{"method": "assets.video_mocap_import", "params": {"sample": true, "wait": true}}
```

```text
→ { "job": 4, "done": true,
    "result": {
      "written": [], "count": 0, "cancelled": false,
      "report": { "frames": ..., "frames_used": ..., "people": 1, "person": 0, "confidence": ...,
                  "reprojection_px": ..., "gaps_filled": [], "gaps_long": [], "contacts": ..., "clips": 1 },
      "clips": [ { "name": "sample_walk", "start_s": 0.0, "duration_s": ..., "foot_slide_m": ...,
                   "planted_frames": ..., "joint_limit_hits": ..., "hand_reach_error_mean_m": ... } ] } }
```

Add `out_dir` to write the clips:

```json
{"method": "assets.video_mocap_import", "params": {"sample": true, "out_dir": "assets/clips", "name": "walk_captured", "wait": true}}
```

## Parameters

Give exactly one source: `keypoints`, `sample: true`, or `network` with `weights` and `video`.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `keypoints` | | A `.keypoints.json` file. |
| `sample` | `false` | Use the sample walk. |
| `video` | | The video (`.webm` or `.mkv` with AV1). With `network` it is the detector's input. With `keypoints` it is only shown beside the points. |
| `network`, `weights` | | The detector's name in the weights manifest, and its weight file. |
| `character` | `demo` | `demo`, `fixture:source`, `fixture:target`, or a `.glb`, `.gltf` or `.bvh` file. |
| `height` | `1.72` | The performer's height in meters, 0.5 to 2.6. |
| `person` | `"largest"` | Who to follow: `"largest"`, a number (0 is the largest person), or `{ time, x, y }` for the person at that pixel at that second. |
| `min_confidence` | `0.3` | Points below this confidence are not used, 0.01 to 0.99. |
| `max_gap` | `0.25` | The longest gap that is filled in, in seconds, 0 to 2. |
| `smooth_hz` | `6` | Smoothing cut-off, 0.5 to 30. Lower is smoother and softens quick moves. |
| `solver` | `WholeBody` | How the motion is moved to the character: `WholeBody` or `Transfer`. See [Compare the solvers](retarget-crowds.md#compare-the-solvers). |
| `foot_plant` | `true` | Hold each foot where it lands. |
| `lifter_weights` | | A weight file for the lifting network. Without it the geometric lifter is used. |
| `weights_manifest` | | Your project's weights manifest. Without it the engine's is used. |
| `name` | the input file's name | The clip's name. Further clips get `-2`, `-3` and so on. |
| `out_dir` | | The folder the clips are written to. Without it the call is a preview. |
| `show` | `false` | Open the import window with the result. |
| `wait` | `false` | Answer when the job has ended. |

Paths are relative to the project, or absolute under the project or the temp dir
([Request paths](safety.md#request-paths)); any other path is `path_outside_project`.

## Follow and stop the job

Without `wait` the reply is `{ job, done: false }`. `job` is a job id such as `video_mocap_import:1`. Pass it to
[`agent.job_status`](jobs.md) to follow the import, and to `editor.cancel_job` to stop it:

```json
{"method": "agent.job_status", "params": {"job": "video_mocap_import:1"}}
{"method": "editor.cancel_job", "params": {"id": "video_mocap_import:1"}}
```

One import runs at a time. Clips are written to a staging folder and moved into `out_dir` when all of them are
complete, so a cancelled or failed import leaves no clip behind.

## Read the report

| Field | Meaning |
| --- | --- |
| `frames`, `frames_used` | Frames in the input, and frames that ended up in a clip. |
| `people`, `person` | How many people were followed, and the number of the chosen one. |
| `confidence` | Mean confidence of the points that were used, 0 to 1. |
| `reprojection_px` | How far the 3D pose, drawn back into the picture, is from the points, in pixels. A large value means the pose does not explain the video. |
| `gaps_filled` | Gaps up to `max_gap`, by body part, with `from` and `to` in seconds. They were filled in. |
| `gaps_long` | Longer gaps. They are not invented: a missing limb is reported, and a stretch without the person ends the clip. |
| `contacts` | Steps found (times a foot stands still). |
| `foot_slide_m` | How far planted feet move on the character, in meters. |
| `planted_frames` | Frames in which a foot is held. |
| `joint_limit_hits` | Times a joint reached its limit. |
| `hand_reach_error_mean_m` | Mean distance between a hand and the place it should reach, in meters. |

If a result looks wrong, check these first:

- The wrong person moves: read `people`, then set `person`.
- The motion is too large or too small: set `height`.
- Quick moves look soft: raise `smooth_hz`.
- Several short clips instead of one: raise `max_gap`, or lower `min_confidence` if the detector is unsure.

Depth is an estimate. One camera sees an arm that points at it only as a short arm, so check poses that move toward
or away from the camera.

## The built-in detector

The detector is off by default. Build the editor with `--features mocap_detector`, get the weight file yourself, and
name it in the request:

```json
{"method": "assets.video_mocap_import", "params": {"network": "movenet-singlepose-lightning", "weights": "capture/detector.onnx", "video": "capture/walk.webm", "out_dir": "assets/clips"}}
```

The engine ships no weight file. A weights manifest lists each network it accepts with its license, the data it was
trained on and the SHA-256 of the file; a file that is not listed, or does not match, is `mocap_weights`. To use your
own network, write a manifest and pass it as `weights_manifest`. The format, and which training data is refused, are
in `docs/formats/mocap-weights.md`.

## Error codes

| Code | Cause |
| --- | --- |
| `mocap_bad_request` | No source or more than one, or a parameter has the wrong type or range. |
| `mocap_bad_character` | `character` cannot be opened or has no humanoid skeleton. |
| `mocap_busy` | Another import is running. |
| `mocap_worker_stopped` | The job's worker ended without a result. |
| `mocap_cancelled` | The import was cancelled; nothing was written. |
| `mocap_json` | The file is not JSON of the `regia-keypoints` shape. |
| `mocap_version` | The file has a newer version than this build reads. |
| `mocap_layout` | The point layout is not `coco17`. |
| `mocap_count` | A person does not have exactly 17 points. |
| `mocap_non_finite` | A number is not finite. |
| `mocap_keypoint` | A coordinate or confidence is out of range, or an id appears twice in a frame. |
| `mocap_time` | Times do not increase, or are out of range. |
| `mocap_camera` | The image size or focal length is not usable. |
| `mocap_limit` | The input is over a size limit. |
| `mocap_empty` | There is no frame, or no person in any frame. |
| `mocap_person` | The chosen person does not exist. |
| `mocap_performer` | The performer's height is not usable. |
| `mocap_setting` | A setting is out of range; the message names it. |
| `mocap_no_motion` | The person is seen too briefly or too incompletely. |
| `mocap_retarget` | The motion does not fit the character. |
| `mocap_weights` | A weight file is missing, altered, not listed or not allowed. |
| `mocap_detector` | The detector failed, or this build has none. |
| `mocap_video` | The video cannot be opened or decoded. |
| `mocap_io` | A file cannot be read or written. |
| `job_start_failed` | The editor could not start the job. |
| `path_outside_project` | A path is outside the project and the temp dir. |

## Fuzzing

`import.keypoints` is in `fuzz.targets` in the editor: it reads a keypoint file and, when the file is accepted,
makes clips from it.
