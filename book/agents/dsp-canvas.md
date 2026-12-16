# DSP canvas inspection

Use `editor.dsp_canvas { view? }` from the `audio` or `editor` toolset to read the nodes and wires on a DSP canvas. The optional `view` is `mixer` or `patch`. The default is `mixer`. An invalid value returns `F0002`.

## Mixer

`editor.dsp_canvas {}` returns `view` (`chain` or `free`), `graph_path` (null if no DSP graph is open), `nodes`, `wires`, `notes`, `snapshots` (names), and `layout_error` (a layout load error when the fallback mixer is used). Chain view puts effect slots on their bus node. Free view places effects on the signal path. An effect node reports its `bus`, `send_bus`, zero-based `slot`, `effect_kind`, and `bypassed` flag. A bus node reports its authored fader and mute and the Audio Mixer meter's `peak_db`, `rms_db`, and `short_term_lufs`.

```json
{ "method": "editor.dsp_canvas", "params": { "view": "mixer" } }
→ {
    "view": "chain",
    "graph_path": "config/audio_graph.ron",
    "nodes": [ ... ],
    "wires": [ ... ],
    "notes": [],
    "snapshots": ["Combat"],
    "layout_error": null
  }
```

Each node has a `key`, a `kind`, and `at` (the authored position or null). `from` and `to` on a wire are node keys. `signal` wires carry the bus path. A `send` wire starts after the sending bus's effects and carries its authored `bus`, level, and tap. `modulation` wires retain their `index`, `target`, `amount`, `enabled`, and optional `curve`. Modulations pointing at patch parameters use `patch_target` nodes. Use `editor.dsp_get` for full document state and compile findings.

Read `editor.audio_mixer_get` before editing a chain. To move the effect at slot `0` on `World` into slot `1` on `Ambience`, call `editor.audio_mixer_chain { op: "move", bus: "World", index: 0, to_bus: "Ambience", to: 1 }`. If `Ambience` has one effect, this appends the moved effect. Both chains change on one history entry. Effect settings and bypass travel with the moved slot. Use `editor.undo` and `editor.redo` to step across the move. Use `editor.dsp_edit` with `set_curve` to change a modulation curve. Consecutive changes of the same curve coalesce between undo boundaries.

## Patch

1. Call `editor.open_asset { path: "assets/audio/rover.audiopatch.ron" }` or `editor.audio_patch_open` with the same `path`.
2. Call `editor.dsp_canvas { view: "patch" }`.
3. Check `open`, `path`, `available`, and `version` before using `nodes` and `wires`. `name` is the patch name and `engine_version` is the patch version this engine reads. For an unsupported or unreadable body, `available` is false and the node and wire lists are empty. `body_error` holds the decoder diagnostic when present. If no patch is selected, the answer is `{ "view": "patch", "open": false }`.

```json
editor.dsp_canvas { "view": "patch" }
→ {
    "view": "patch",
    "open": true,
    "available": true,
    "path": "assets/audio/rover.audiopatch.ron",
    "name": "rover",
    "version": 1,
    "engine_version": 1,
    "body_error": null,
    "nodes": [ ... ],
    "wires": [ ... ]
  }
```

The model contains parameter, layer, and output nodes. `patch_curve` wires report `curve_kind` (`volume`, `pitch`, or `filter`), their index in the layer's curve list, and `points` as pairs of parameter input and curve output. Crossfade, trigger, and output wires have kinds `patch_crossfade`, `patch_trigger`, and `patch_output`. A curve with a missing driver has no wire. Parameter and layer node indices refer to declaration order. The output bus defaults to `Sfx`. The canvas reports the file's stored version and leaves its bytes unchanged.

## Dock

Opening an audio patch with `editor.open_asset` focuses the DSP Graph dock. The dock draws the mixer projection and, when a patch is open, the patch projection, on the shared node canvas. Node buttons, zoom buttons and the check-file buttons are keyboard controls with accessible names. Pan, zoom, selection and reroute points are view state: they stay off the saved document and off the undo stack. A node move uses `editor.dsp_edit`. A patch parameter edit uses `editor.audio_patch_edit`. `editor.capture_panel` accepts `dsp_graph` and draws this dock. When the stored version is older and the body can be edited, the dock also shows Upgrade patch. Activating it is `editor.audio_patch_edit` with `upgrade` true, one global undo entry.
