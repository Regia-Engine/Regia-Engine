# `<name>.keypoints.json` (2D body points of a video, v1)

Spec: `docs/specs/85-retarget-crowds.md` § 2.7. Read by the video motion capture import
(`regia_asset_pipeline::video_mocap`, agent method `assets.video_mocap_import`, ADR-17670). Any tool that
finds body points in a video can write this file; the engine never needs the video itself. Registered in
`cargo xtask check-formats` (`mocap-keypoints`). No earlier version exists.

```json
{
  "format": "regia-keypoints",
  "version": 1,
  "layout": "coco17",
  "image_size": [1280, 720],
  "camera": { "focal_px": 1100.0 },
  "frames": [
    { "time": 0.0,  "people": [ { "id": 1, "keypoints": [[652, 96, 0.9], "... 17 rows"] } ] },
    { "time": 0.04, "people": [] }
  ]
}
```

| Field | Meaning |
|---|---|
| `format`, `version` | `regia-keypoints` and `1`. They are read first, so a newer file is refused with `mocap_version`, not with the first field that changed. |
| `layout` | `coco17`: nose, left eye, right eye, left ear, right ear, left shoulder, right shoulder, left elbow, right elbow, left wrist, right wrist, left hip, right hip, left knee, right knee, left ankle, right ankle. Left and right are the person's own. |
| `image_size` | Width and height in pixels, up to 32768 each. |
| `camera.focal_px` | Optional focal length in pixels. Without it a vertical field of view of 60 degrees is assumed. |
| `frames` | Up to 108000 frames; `time` is in seconds and strictly increases. The frame rate may vary. |
| `people` | Up to 64 people per frame; an empty list is a frame in which nobody was found. |
| `id` | Optional number that a tracker gave the person; it may appear once per frame. Without ids the import follows people by position. |
| `keypoints` | 17 rows of `[x, y, confidence]`, or the same 51 numbers in one flat list. Pixels from the top left corner, `y` down; confidence from 0 (not seen) to 1. |

- A file is at most 256 MiB. Every number must be finite.
- Refusals carry an error code: `mocap_json`, `mocap_version`, `mocap_layout`, `mocap_count`,
  `mocap_non_finite`, `mocap_keypoint`, `mocap_time`, `mocap_camera`, `mocap_limit`, `mocap_empty`.
- Unknown fields are ignored, so a tool may add its own.
- `regia upgrade-project` lists the file and leaves it in place. A `.keypoints.json` without the `format`
  key belongs to another tool and is skipped.
- Fuzzed by `keypoint_file_fuzz` (`crates/regia_asset_pipeline/tests/fuzz.rs`) and the `import.keypoints`
  target; corpus `mocap-keypoints/v1.json`.
