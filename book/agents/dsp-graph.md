# DSP graph (agents)

Read the project's DSP graph runtime and set its game parameters (`docs/specs/130-audio-dsp-graph.md`
§ 3, § 6 and § 8, ADR-10313, ADR-10768). This page covers the **runtime half**: `audio.dsp_state`
and `audio.dsp_set`. The editor panel's `editor.dsp_*` methods are added by the editor work items.

The graph lives in `config/audio_graph.ron` (format `dsp-graph` v1, `docs/formats/audio-graph-ron.md`).
It holds control-rate **modulators** (`constant`, `lfo`, `random`, `bus_meter`, `patch_param`,
`game_param`) and **modulations** that route a modulator onto a live target: `bus_volume`,
`bus_filter_cutoff`, `send_level` or `patch_parameter`. `regia::DefaultPlugins` installs
`regia_audio::DspGraphPlugin`, which reads the file on the first frame:

- no file: the runtime does nothing, and the mix is bit for bit what it was without the plugin;
- a file that does not read or validate (a newer `format_version`, a target that is not live such
  as a reverb parameter, a bus or send the bus tree does not have): the graph stays **off** and one
  warning names the reason;
- a valid file: the graph runs.

Both methods need `regia_audio::AudioPlugin`; without it they return `UNSUPPORTED` (`F0013`).

## How the runtime computes a value

Once per modulation tick (at most `tick_hz` times per second of game time, 1..=240, default 60),
each target that has at least one enabled modulation gets

```
value = base + Σ amount · curve(modulator value)
```

summed in declaration order, then:

- `bus_volume` and `send_level`: clamped to −100..=48 dB, the mixer's own range. The base is the
  level the mixer applied (fader, snapshot blend and ducking) or the send's snapshot or layout level.
  The clamp never moves the base: a bus the game set to +10 dB stays at +10 dB with a zero sum.
- `bus_filter_cutoff`: every finite cutoff is forwarded unclamped (a 10 Hz neutral high-pass stays
  10 Hz with a zero sum). The base is the active snapshot's cutoff, else the first low- or high-pass
  the layout authored on the bus.
- `patch_parameter`: clamped to the parameter's declared min/max, from the target the game set.

A non-finite sum is replaced by the base, and a sum past its range is cut at the bound. Both count in
`dsp_rejected_values`. A target whose modulations are all disabled is never written. Bus, filter and
send writes are 10 ms tweens; patch parameters slew by their own `smoothing_secs`.

Modulators run on **game time**: a paused game holds them, an output suspend loses nothing, and a hot
reload of an unchanged file continues every LFO where it was. The `lfo` waveforms start at phase 0
with `sine` at 0 rising, `triangle` at 0 rising, `saw` at −1 and `square` at +1. A `random`
modulator's step `n` is the `n + 1`-th output of SplitMix64 seeded with `seed`, mapped onto −1..=1.

## Read the runtime

`audio.dsp_state` (read-only).

```json
{ "method": "audio.dsp_state" }
→ {
    "loaded": true,
    "path": "/home/me/mygame/config/audio_graph.ron",
    "load": { "status": "loaded", "modulators": 2, "modulations": 2 },
    "tick_hz": 60,
    "time_secs": 12.5,
    "modulators": [
      { "name": "wind", "kind": "lfo", "value": 0.42 },
      { "name": "throttle", "kind": "game_param", "value": 6.0 }
    ],
    "targets": [
      { "target": "bus_filter_cutoff(Ambience)", "modulations": 1,
        "base": 4000.0, "sum": 924.0, "value": 4924.0, "dropped": false },
      { "target": "bus_volume(Sfx)", "modulations": 1,
        "base": 0.0, "sum": -6.0, "value": -6.0, "dropped": false }
    ],
    "game_params": [["speed", 6.0]],
    "counters": {
      "dsp_rebuilds_total": 0, "dsp_rejected_values": 0, "dropped": 0,
      "sync_runs": 750, "evaluations": 750, "writes": 1500,
      "reapplies": 0, "write_failures": 0
    }
  }
```

- `load.status` is `no_file`, `loaded`, or `off` with `code` and `message` (the codes of
  `docs/formats/audio-graph-ron.md`, or `dsp_io_failed` for a file that could not be read).
- `targets[].base` and `value` are `null` while the target has nothing to write to: a muted bus, a
  bus with no low- or high-pass, a patch that is not spawned, or a dropped target.
- `dropped` (on a target and as a counter) marks a bus or send route the live bus tree no longer has,
  for example after `config/audio.ron` was hot-reloaded without it.

Counters:

| Counter | Meaning |
|---|---|
| `dsp_rebuilds_total` | Bus-tree rebuilds by `Audio::set_bus_layout`, one per rebuild (a chain, bypass, route or tap edit). Level-only edits do not count. A rebuild stops playing voices; the runtime writes its values again onto the new tracks. |
| `dsp_rejected_values` | Values replaced (non-finite) or cut (past the range) at the mixer boundary. |
| `dropped` | Targets whose bus or send route is gone, as of the last tick. |
| `sync_runs` | Times the runtime's step ran (its `audio.dsp_sync` span). 0 without a loaded graph. |
| `evaluations` | Modulation ticks; never more than `tick_hz` per second of game time. |
| `writes` | Tween writes made by modulation ticks. |
| `reapplies` | Writes between ticks because the mixer moved a base (a snapshot, a fader, ducking) or rebuilt its tracks (a layout rebuild, an output resume). |
| `write_failures` | Writes the mixer refused. 0 in a healthy run. |

## Set a game parameter

`audio.dsp_set` (play permission) sets a `game_param` modulator, by the modulator's own name or by
the game parameter it reads. It is what `Audio::dsp_set` does in game code. The value is used from
the next modulation tick. A finite number past the `f32` range is clamped to it.

```json
{ "method": "audio.dsp_set", "params": { "name": "speed", "value": 12.5 } }
→ { "name": "speed", "value": 12.5 }
```

## Errors

| Code | When | What to do |
|---|---|---|
| `F0013` | No `AudioPlugin` in the app. | Add `regia_audio::AudioPlugin`. |
| `F0002` | `name` missing, empty or longer than 64 bytes; an unknown parameter; params not an object. | Fix the parameters. |
| `dsp_unknown_modulator` | No loaded graph has a `game_param` modulator of that name (or the name is a modulator of another kind, or no graph is loaded). | `audio.dsp_state` lists the loaded modulators and their kinds. |
| `dsp_bad_value` | `value` missing, not a number, or not finite. | Pass a finite number. |

The load outcome (`load.code`) can also carry the file codes: `dsp_graph_newer_format`,
`dsp_graph_parse_failed`, `dsp_param_not_live`, `dsp_bad_name`, `dsp_bad_value`,
`dsp_unknown_modulator`, `dsp_unknown_bus`, `dsp_unknown_send`, `dsp_too_many_modulators`,
`dsp_too_many_modulations`, `dsp_curve_not_sorted`, and the runtime's own `dsp_io_failed`.

## Verify a modulation

1. `audio.dsp_state`: `loaded` is `true` and `load.status` is `loaded`.
2. Step the game a few frames (`play.step`) and read `audio.dsp_state` again: `evaluations` grew,
   each target's `value` lies between `base` and `base + sum`, and `write_failures` is 0.
3. For a `game_param`, call `audio.dsp_set` and step one frame: the target's `sum` moves by
   `amount · value`.
4. To hear it, read the bus meters (`audio.bus_meters`, see [Audio mixer](audio-mixer.md)).

Runtime recovery (ADR-10875): held bus, filter and send sums are reapplied after
track replacement, including starting or ending a render-out mixdown, on the next
DSP step. A mixer volume write invalidates the held output even if the numeric
base did not change. Muting reports null `base` and `value`; unmuting restores the
held sum between evaluation ticks. `audio.dsp_set` resolves a modulator's own
name before a parameter-name alias, so a colliding alias cannot change another
modulator's parameter.

## Edit the graph in the editor

The **DSP Graph** panel (panel id `dsp_graph`) and six editor methods edit
`config/audio_graph.ron` (spec 130 § 5 and § 8, ADR-10788). The panel and the methods call the same
functions, so every edit is the same undo entry either way. Compile is the runtime's own
(`regia_audio::dsp::compile::compile_document`); the editor does not evaluate the graph.

| Method | Permission | Params | Result |
|---|---|---|---|
| `editor.dsp_open` | read | `{ path? }` (default `config/audio_graph.ron`) | the document (below), freshly compiled |
| `editor.dsp_new` | assets | `{ path? }` | an empty, unsaved document; `dsp_file_exists` when the file is there. Nothing is written until `editor.dsp_save`. |
| `editor.dsp_get` | read | `{}` | the document |
| `editor.dsp_edit` | edit_scene | `{ ops: [...] }` (1..=512) | the document plus `changed`; all ops or none, one undo entry |
| `editor.dsp_compile` | read | `{}` | `{ ok, graph_hash, modulators, targets, errors, diff: [{ file, bytes_written }] }`; writes nothing |
| `editor.dsp_save` | assets | `{}` | `{ written: [{ path, bytes }], untouched: [path], graph_hash }` |

The document: `{ open, path, dirty, on_disk, tick_hz, view, modulators: [{ name, kind, fields }],
modulations: [{ index, target, label, from, amount, curve, enabled }], layout: { nodes, notes,
patches }, graph_hash, errors: [{ code, message, modulator, target }], live, undo_depth }`. `live` is
the `audio.dsp_state` answer when the editor world has a mixer, else `null`.

### Ops

```json
{ "method": "editor.dsp_edit", "params": { "ops": [
  { "op": "add_modulator", "name": "wind", "kind": "lfo", "fields": { "shape": "sine", "rate_hz": 0.11 } },
  { "op": "add_modulation", "target": { "kind": "bus_filter_cutoff", "bus": "Ambience" },
    "from": "wind", "amount": 2200.0, "curve": [[-1.0, 0.2], [1.0, 1.8]] },
  { "op": "move_node", "key": "mod:wind", "at": { "x": -260.0, "y": 90.0 } }
] } }
```

| Op | Fields |
|---|---|
| `add_modulator` | `name`, `kind` (`constant`, `lfo`, `random`, `bus_meter`, `patch_param`, `game_param`), `fields`: `constant { value }`, `lfo { shape?, rate_hz, phase? }`, `random { rate_hz, seed? }`, `bus_meter { bus, figure?, attack_secs?, release_secs? }`, `patch_param { patch, parameter }`, `game_param { name }` |
| `remove_modulator` | `name`; its modulations and its canvas position go with it |
| `set_modulator` | `name`, `kind`, `fields` (replaces the source, keeps the name) |
| `add_modulation` | `target { kind, bus?, send?, patch?, parameter? }`, `from`, `amount`, `curve?` (`[[x, y], ...]`), `enabled?` |
| `remove_modulation`, `set_amount`, `set_curve`, `set_enabled` | `index` (in `modulations`), then `amount`, `points` (`null` clears) or `enabled` |
| `add_note` | `text`, `at` (`{ x, y }` or `[x, y]`) |
| `move_node` | `key` (`bus:World`, `mod:wind`), `at` |
| `set_view` | `view`: `chain` or `free` |
| `set_tick_hz` | `tick_hz` |

The mixer ops (`mixer_*`) and patch edits (`patch_set`) of spec 130 § 8 are not in this version:
edit chains, sends and snapshots with `editor.audio_mixer_*` ([Audio mixer](audio-mixer.md)).

An edit refuses only what can never become valid (a duplicate or blank name, a cap, an index out of
range, a number that is not finite). A name that does not resolve in the project (a bus that
`config/audio.ron` lacks, a patch or parameter no `.audiopatch.ron` under `assets/` declares) is
accepted and shows up in `errors`: fix it, or the save refuses. Edits resolve names
against current project files, including patches added or removed since opening the graph.
Undo and redo refresh the panel's compile and `editor.dsp_get` hash and errors for the
restored document (ADR-10857).

A `random` seed defaults to 0 only when omitted. A present seed must be a u64 integer
(0..=18446744073709551615); negative, fractional, string, null and other values return
`dsp_bad_value`. A refused batch changes neither the document nor its undo history.

### Compile, the graph hash and save

`editor.dsp_compile` validates everything in one pass: the file rules, the names against
`config/audio.ron` and the project's patches, and the **modulation-loop rule**. `graph_hash` is 16
hex digits over what the runtime runs: `tick_hz`, each modulator and its source, and each target's
enabled modulations. The canvas layout and disabled modulations do not change it. After a save,
`audio.dsp_state` reports the same `graph_hash` once the runtime has loaded the file, so an agent
can confirm that the game runs exactly the graph it saved.

`editor.dsp_save` compiles first. With any issue it writes **nothing**: the error's `data.reason` is
the first issue's code and `data.issues` lists them all. Otherwise it writes the file atomically with
the format's serializer, and only when the document changed (an unchanged file keeps its bytes and is
listed in `untouched`).

**Loops.** A `patch_param` modulator that reads a parameter which, through one or more enabled
modulations, is driven by that same modulator is a loop of parameters with nothing measured in
between; it latches at the clamp. Compile reports it as `dsp_graph_cycle` (one issue per loop, its
members in order) and save refuses it. Disable or remove one modulation of the loop. A `bus_meter`
modulator that follows a bus its own modulation shapes is **not** a cycle: a meter reads the previous
tick's audio and is legal (spec 130 § 4).

### Panel

The panel lists the modulators (with their number fields editable in place), the modulations
(enable, amount, clear curve, remove), the add rows, the view (`chain` or `free`), the tick rate,
notes, the issues of the last compile and the graph hash, and the **Open**, **New**, **Compile** and
**Write targets** buttons. Every control is reachable with Tab and operated with Enter or Space;
fields take typed text and arrow keys.

### Editor errors

| Code | When | What to do |
|---|---|---|
| `dsp_no_project` | No project is open. | Open a project. |
| `dsp_no_document` | No graph is open. | `editor.dsp_open` or `editor.dsp_new`. |
| `dsp_file_exists` | `editor.dsp_new` names a file that is there. | `editor.dsp_open` it. |
| `dsp_io_failed` | The file could not be read (missing) or written. | Check the path; `editor.dsp_new` creates a new graph. |
| `dsp_bad_path` | `path` is not a relative `.ron` path inside the project. | Pass `config/audio_graph.ron` or another project path. |
| `dsp_bad_op` | An op is unknown, a required field is missing, or a field is unknown. | Use the op table above. |
| `dsp_bad_index` | A modulation `index` is out of range. | Read `modulations[].index` from `editor.dsp_get`. |
| `dsp_unknown_target` | `target` is missing or is not an object with its fields. | `{ kind, bus }`, `{ kind, bus, send }` or `{ kind, patch, parameter }`. |
| `dsp_param_not_live` | A target kind other than the four live targets. | Use `bus_volume`, `bus_filter_cutoff`, `send_level` or `patch_parameter`. |
| `dsp_bad_value` | A number that is not finite, a present random seed that is not a u64, an unknown LFO shape, meter figure or view. | Fix the value. |
| `dsp_bad_name` | A blank or duplicate modulator name, or a blank node key. | Pick a new name. |
| `dsp_unknown_modulator` | `remove_modulator`/`set_modulator` or a modulation's `from` names no modulator. | Add the modulator first. |
| `dsp_too_many_modulators`, `dsp_too_many_modulations` | Past 64 modulators or 256 modulations. | Remove some. |
| `dsp_graph_cycle` | Compile or save: a modulation loop through patch parameters. | Disable or remove one modulation of the loop. |

Compile and save also report the file codes listed under [Errors](#errors) (`dsp_unknown_bus`,
`dsp_unknown_send`, `dsp_unknown_patch`, `dsp_unknown_param`, `dsp_curve_not_sorted`, ...), and
`editor.dsp_open` returns `dsp_graph_newer_format` or `dsp_graph_parse_failed` for a file it cannot
read.

## Audition

`editor.dsp_audition` (editor only, read permission, **heavy**; spec 130 § 7, ADR-10787) renders a
probe through a DSP graph with the offline render-out mixer and reports what came out. It is the
same mixer a render-out job uses: the edit world's output is set aside for the render, every voice
playing in the edit world ends (as at a mixdown, ADR-8052), and the play world is not touched.

```json
{ "method": "editor.dsp_audition",
  "params": { "frames": 96000, "probe": "sine_440", "bus": "Ambience", "taps": ["Master", "Ambience", "Reverb"] } }
→ { "frames": 96000, "steps": 120, "step_frames": 800, "sample_rate": 48000, "probe": "sine_440",
    "bus": "Ambience", "graph": { "source": "file", "modulators": 1, "modulations": 1 },
    "hash": "3f0c…", "taps": [ { "bus": "Master", "peak_db": -6.4, "rms_db": -9.9, "true_peak_db": -6.4,
    "hash": "3f0c…", "nonfinite_samples": 0 }, … ] }
```

| Param | Default | Meaning |
|---|---|---|
| `frames` | 480000 | Stereo frames at 48 kHz, 1..=480000 (10 s). |
| `probe` | `sine_440` | `silence`, `sine_440` (440 Hz at −6 dBFS) or `sound:<name>` (a sound the edit world has registered under that name, else a project-relative sound file). The probe loops for the whole render. |
| `bus` | `Master` | The regular bus the probe plays on. |
| `taps` | `["Master"]` | Up to 33 buses to report: `Master` (the mix after the master limiter) and any bus or send bus (post-fader stems). |
| `graph` | the open document | `dsp-graph` RON text. Without it: the DSP Graph panel's open document as edited (saved or not; see [Edit the graph in the editor](#edit-the-graph-in-the-editor)), else `config/audio_graph.ron`, else no graph (`graph.source` says which: `param`, `document`, `file`, `none`). |

The open document is compiled first, exactly as `editor.dsp_compile` compiles it (every validation
issue against the project names read at open, and the modulation-loop check): a document with any
issue, `dsp_graph_cycle` included, renders nothing and answers the first issue's code with every
issue in `data.errors`. Graph text and the project file are read and installed as the runtime loads
them, so they answer the reader's or the runtime's code.

How it renders:

- The graph runs on a **fresh** modulation runtime: game time starts at 0 and no game parameter is
  set, whatever ran in the edit world before. The edit world's own runtime is put back afterwards
  and writes its values again at its next step.
- Time advances in fixed 60 Hz game steps of 800 frames (the last one shorter when `frames` is not a
  multiple of 800). Each step is one `AudioSync` tick, one `DspSync` step and one rendered block,
  as a game frame of the runtime. `steps` is how many ran.
- Nothing reads the wall clock or the GPU, so **the same request gives the same figures and
  hashes**, and `hash` equals the hash of the runtime's own mix of the same graph, probe and steps.

Each tap reports the figures the bus meters compute, over the whole render rather than a 50 ms hop:
`peak_db` (sample peak of both channels) and `rms_db` (RMS of both channels together), in dBFS,
floored at −100 (silence reads −100). The `Master` tap adds `true_peak_db` (dBTP, the loudness
meter's BS.1770-4 true peak). `hash` is FNV-1a 64 over the tap's interleaved `f32` samples (bit
patterns, little endian), as 16 hex digits; the top-level `hash` is the master's.

Audition errors (`data.code`; a graph error also lists every finding in `data.errors` as
`{ code, message, modulator, target }`):

| Code | When | What to do |
|---|---|---|
| `dsp_bad_value` | `frames` outside 1..=480000 or not an integer; `taps` empty, longer than 33, not a list of names, or naming a bus twice; `bus` or `graph` not a string. | Fix the parameter. |
| `dsp_unknown_bus` | A tap names no bus of the layout, or `bus` names no regular bus (a send bus cannot take the probe); also a graph target on a missing bus. | `editor.audio_mixer_get` lists the buses. |
| `dsp_bad_probe` | The probe is not `silence`, `sine_440` or `sound:<name>`, or the sound does not load. | Pass one of the three forms. |
| `dsp_audition_mixer_down` | The edit world has no audio mixer, its output is suspended (every window hidden), or a render-out job is already rendering. | Bring an editor window to the front, or wait for the render-out job. |
| `dsp_io_failed` | `config/audio_graph.ron` exists but cannot be read. | Check the file's permissions. |
| the graph's codes | The graph does not read, compile (open document) or install: `dsp_graph_cycle` (open document only), `dsp_graph_newer_format`, `dsp_graph_parse_failed`, `dsp_param_not_live`, `dsp_bad_name`, `dsp_unknown_modulator`, `dsp_unknown_send`, `dsp_unknown_patch`, `dsp_unknown_param`, `dsp_too_many_modulators`, `dsp_too_many_modulations`, `dsp_curve_not_sorted`. | Fix the graph; nothing was rendered and the mixer is as it was. |

To check a modulation by ear-free numbers: audition the same probe once with a graph whose
modulation is disabled (`enabled: false`; it renders bit for bit as no graph, same `hash`) and
once with it enabled, and compare the tap figures. A low-pass swept down by an LFO lowers the
tap's `rms_db`; a bus-volume modulation moves the bus tap and the master but not the other buses.

## The `audio_lab` DSP page

The `audio_lab` sample's DSP page runs a project's graph end to end on the runtime, so an agent can
check that the graph it saved is the graph the game plays (spec 130 § 12, M5, ADR-12525). It reads
`<dir>/config/audio.ron` (the default tree when there is none) and `<dir>/config/audio_graph.ron`,
loops the 440 Hz −6 dBFS probe on the `Ambience` bus and watches the two values the graph writes
on that bus: `bus_volume(Ambience)` and `bus_filter_cutoff(Ambience)`.

```sh
audio_lab --headless --project <dir> --exit-after-frames 600
# INFO audio_lab: dsp page: <moves> bus level moves in <frames> frames
```

- **Live page** (`audio_lab::dsp_page::DspPagePlugin`): the runtime's `DspGraphPlugin` for the
  project, on the lab's fixed 16 ms frames. `DspPage::steps` counts the frames since the graph
  loaded; `DspPage::bus_level_moves` counts the frames on which either Ambience value differed from
  the previous frame. With no graph, or a graph that does not load, both stay 0. `audio.dsp_state`
  answers as in [Read the runtime](#read-the-runtime): its `graph_hash` is the saved file's.
- **Runtime take** (`audio_lab::dsp_page::render_dsp_page(root, frames)`): a fresh headless mixer on
  the project's tree loads the file through the runtime's loader, loops the probe and renders
  `frames` stereo frames in the audition's fixed steps of 800 frames at 48 kHz (tick the mixer, step
  the graph, render the block). Its `hash` is FNV-1a 64 over the interleaved `f32` mix, the
  audition's `hash`: **`editor.dsp_audition {"frames": F, "bus": "Ambience", "probe": "sine_440"}`
  of the saved graph equals the runtime take of `F` frames, bit for bit.**

The acceptance test `samples/audio_lab/tests/agent_wind_on_ambience.rs` is the scenario: an agent
calls `editor.dsp_new`, `editor.dsp_edit` (the wind LFO and the Ambience cutoff modulation of
[Ops](#ops)), `editor.dsp_save` and `editor.dsp_audition`; the lab loads the file with the saved
`graph_hash` and its counter moves on fixed frames; the runtime take's hash equals the audition's.
A patch edit (`set_amount`), save and `dsp_reload` repeats the comparison with a new graph hash and a
new audio hash.

Runtime take errors (`DspPageError::code()` returned by `render_dsp_page`; the sample binary exits non-zero only for `dsp_page_layout`, and a live run with no loaded graph logs `0 bus level moves in 0 frames` and exits 0):

| Code | When | What to do |
|---|---|---|
| `dsp_page_layout` | `config/audio.ron` is there but does not read or parse. | Fix the bus tree file. |
| `dsp_page_no_bus` | The bus tree has no `Ambience` bus. | Add the bus (the default tree has it). |
| `dsp_page_graph_off` | `config/audio_graph.ron` is missing or did not load (the load status is in the message). | Save the graph with `editor.dsp_save`; fix what `editor.dsp_compile` reports. |
| `dsp_page_mixer` | The offline mixer refused the probe or a block. | Read the message; the take is not comparable. |
| `dsp_page_bad_frames` | `frames` is 0. | Pass at least 1. |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.dsp_compile
editor.dsp_get
editor.dsp_new
editor.dsp_open
editor.dsp_save
```

## Inspect the canvas

Use `editor.dsp_canvas { view? }` for the mixer and open patch node projections. See [DSP canvas inspection](dsp-canvas.md) for wire fields and mixer operations.
