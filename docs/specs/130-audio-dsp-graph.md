# 130 — Audio DSP graph: a node canvas over the mixer's effect chains and audio patches

Status: design (ADR-10313, proposed). Written 2026-11-21 by the spec-dsp-graph work at the v0.7 roll-up head
`07fe7e6e76` (integ-v07a). No engine code changes with this spec; the build changes of § 12 implement it, each with
acceptance tests that fail on its base. Plan row: `plan-v07-to-v10.md` § 2.3 item F (v0.8 editor wave 2), parity row
P-226, which ADR-7752 deferred as "a node-based procedural audio graph" until a spec existed; this is that spec. The
plan's decision 4 (whether the DSP graph is in v0.8 "complete") is answered: the owner ruled editor wave 2 in on
2026-11-23 (O-WAVE2, ADR-10625 point 4).

Provenance marks, as in spec 120: **[REG]** exists in Regia today and is reused unchanged; **[NEW]** a Regia design
decision whose reasoning is here and in ADR-10313; **[PUB]** follows a cited public convention (§ 14). Nothing here
comes from another engine's code or documentation.

## 1. Goal and scope

Authors (people and agents) mix and process sound in two places today: the bus tree with its per-bus effect chains
(`config/audio.ron`, the Audio Mixer dock) and parametric audio patches (`.audiopatch.ron`). Chains are lists, patch
layers are lists, and there is no way to *route control* — nothing can make one thing follow another (a filter that
opens with a game parameter, a send level that follows a bus's loudness) except code.

The DSP graph gives that one surface:

- a **node canvas** that shows the mixer (buses, effect chains, sends, snapshots) and any number of patch assets as
  one picture, editing the *existing* formats through the *existing* operations — no second source of truth [REG];
- a **modulation layer**: control-rate sources (constants, LFOs, stepped random, bus-meter followers, patch
  parameters, game-set values) routed onto live-audio targets (bus volume, bus low/high-pass cutoffs, send levels,
  patch parameters) with amounts and curves [NEW];
- a **deterministic audition**: the compiled graph rendered by the offline mixer with fixed steps, so a change can be
  heard and *measured* without a wall clock [REG renderer, NEW surface].

Out of scope (§ 13): per-voice DSP chains inside a patch, user code nodes, audio-rate (sample-accurate) modulation,
third-party plugin formats, and the music stem system (`.music.ron` keeps its own surface, `specs/16` § 3a).

Desktop editor only for the panel (`regia_editor`, layer 6); the modulation runtime and file are runtime code and
build for Linux, Windows and Android aarch64 like the rest of `regia_audio` [REG].

## 2. Model

Three layers, one document per project.

### 2.1 The mixer view [REG]

The bus tree of `config/audio.ron` (spec 16 § 1, `audio-buses` v1) is drawn as nodes: one node per bus (input pin
"from parent/voices", output pin "to parent"), its effect chain as ordered slots in the node, sends as labeled wires
to send-bus nodes, snapshots in a side strip. The panel edits exactly what the Audio Mixer dock edits — chain
add/remove/move/bypass, send level/tap/remove, snapshot save/blend/delete, faders and mutes — through the same
`editor.audio_mixer_*` operations (spec 19 § 10.11, ADR-8354), so the two views can never disagree and every edit is
the same undo entry. Bus nodes carry the existing meter taps (peak, RMS, LUFS at the 50 ms hop) as live bars
(`book/agents/audio-mixer.md`).

Two presentations, a per-document preference:

- **Chain view** (default): effects stay stacked inside their bus node, as the dock lists them.
- **Free view**: every effect is its own node on the wire between buses; dragging an effect node onto another bus is
  a remove-plus-insert (one undo entry), the same op the dock's Move does across chains.

The graph adds no bus-tree capability the dock lacks; adding and removing buses stays a dock/list operation in v1
(§ 13 lists widening it as a project decision).

### 2.2 The patch view [REG]

A `.audiopatch.ron` asset opens as a graph: parameter nodes on the left, layer nodes (`loop`, `keys`, `one_shot`,
`granular`) in the middle with their volume/pitch/filter curves drawn on the parameter wires, the patch's bus as the
output node. Editing a patch through the canvas writes the file with `AudioPatchDef::{from_ron, to_ron}` — the same
serializer the loader uses — at the current version (v3, ADR-10469). The editor offers the runtime's existing
migrator for explicit upgrade of an older patch [REG formats, ADR-7226, ADR-14366].

### 2.3 The modulation layer [NEW]

A **modulator** is a control-rate source; a **modulation** is a wire from a modulator to a live target carrying an
amount and an optional curve. Both live in `config/audio_graph.ron` (§ 4). Modulators:

| Kind | Fields | Value |
|---|---|---|
| `constant` | `value` | always `value` |
| `lfo` | `shape` (`sine`, `triangle`, `saw`, `square`), `rate_hz` (0 < r ≤ 20), `phase` (0..=1, default 0) | the waveform at −1..=1; `square` is −1/1, `saw` −1..=1 rising, `triangle` −1..=1 |
| `random` | `rate_hz` (0 < r ≤ 20), `seed` (u64) | a new uniform −1..=1 value every `1/rate_hz`, from a seeded sequence; the same seed renders the same series [NEW names, standard stepped-noise shape] |
| `bus_meter` | `bus`, `figure` (`peak_db`, `rms_db`), `attack_secs`, `release_secs` (0..=5, default 0.01/0.1) | the bus's meter figure through a one-pole attack/release follower, in dB (the raw figure, not re-centred), so a modulation with an amount in dB per dB lifts loud passages |
| `patch_param` | `patch` (asset name), `parameter` | the patch parameter's current smoothed value, in the parameter's own units |
| `game_param` | `name` | a value the game sets (`Audio::dsp_set`); 0 until set |

A **target** is one of (v1 live set — exactly the values that already have live tweenable handles, spec 16 § 1):

| Target | Unit | Range | Backed by [REG] |
|---|---|---|---|
| `bus_volume { bus }` | dB *offset* added to the fader/snapshot level | −100..=48 dB absolute after the sum (`MUTE_DB..=MAX_BUS_DB`, the runtime's own bus range) | snapshot volume tweens |
| `bus_filter_cutoff { bus }` | Hz, setting every low- and high-pass on the bus | every finite cutoff `Buses::set_filter_cutoffs` forwards. The setter does not clamp, so the window is that whole domain and not a closed band. `BusEffect::of_kind` authors the neutral high-pass at 10 Hz, and a modulation whose sum is 0 leaves that base at 10 Hz. A non-finite cutoff is ignored by the setter, not raised to a floor | snapshot `filter_cutoffs` tweens |
| `send_level { bus, send }` | dB offset on the route | −100..=48 dB absolute after the sum (`MUTE_DB..=MAX_BUS_DB`, the range `set_send_volume` already keeps) | snapshot `send_volumes` tweens |
| `patch_parameter { patch, parameter }` | the parameter's own units, clamped to its declared min/max | per parameter | `patch.set` slewed targets |

Anything else (a reverb's feedback, a compressor's ratio, …) is refused: those parameters are fixed when the bus
tracks are built and have no live handle; the error is `dsp_param_not_live`. Widening the live set is item § 13
(each new handle needs its own de-click rule and is a lane of its own).

**Combination law** (pinned; tests assert it): the modulated value of a target in one game tick is

```
base + Σ over its modulations of  amount_i · curve_i(modulator_value_i)
```

then clamped to the target's range, then slewed by the target's smoothing (the patch parameter's own
`smoothing_secs`; bus and send targets slew over 10 ms — `DECLICK_FADE`, the engine's minimum crossfade, ADR-544).
For `bus_volume` and `send_level` the clamp range is the −100..=48 dB rows in the table above. For `bus_filter_cutoff` the
range is every finite Hz, the domain `Buses::set_filter_cutoffs` already accepts (it does not clamp). Clamping a
finite filter sum is a no-op, so the law adds no floor. A non-finite filter result is rejected, not raised.

**The clamp never rewrites a game-set level** (pinned; tests assert it). The range a bus or send target clamps to
is the runtime's own range, −100..=48 dB (`MUTE_DB..=MAX_BUS_DB`, which `Buses::set_volume` and
`Buses::set_send_volume` already apply to every level a game sets, `finite_db`), never the mixer dock's authoring
windows (fader −80..=6 dB, sends −60..=6 dB: `FADER_MIN_DB`, `FADER_MAX_DB` and `SEND_MIN_DB` in the editor). A
patch parameter clamps to its own declared min/max, as before. Because every base is already inside its target's range, the clamp
can only limit the modulations' contribution, never move the base:

- a target with no enabled modulation is not evaluated by the law at all: its base passes through untouched, so
  adding a DSP graph, or a modulation that is disabled, changes no level;
- with enabled modulations the result lies between `base` and `base + Σ` (inclusive), so it equals the base when
  `Σ = 0` (an amount of 0, a curve that maps to 0, a constant 0 modulator) and moves only in the direction of `Σ`;
- a game that sets a bus to +10 dB or a send to −80 dB keeps that level when a modulation is attached; only a sum
  past −100 or +48 dB is cut at the bound;
- a `bus_filter_cutoff` base that is finite is already inside its window. That includes the 10 Hz neutral
  high-pass from `BusEffect::of_kind("high_pass")`. A zero sum leaves 10 Hz at 10 Hz. The law does not clamp
  `Buses::set_filter_cutoffs`, and it does not replace a finite cutoff with a floor. A non-finite result is
  counted in `dsp_rejected_values` (§ 3 rule 5).

The editor's DSP panel may show the dock's windows as slider ranges for the *base* it authors, but the runtime law
does not read them.
`curve_i` is a polyline over the modulator's −1..=1 (or the source's own) range, identity when absent. The base is
the fader/snapshot/send level after the snapshot blend, or the parameter's current target. The law is evaluated once
per game tick, in declaration order of the modulations (sums commute; the order exists so byte-exact round trips and
tests are stable).

## 3. Real-time safety rules [REG pattern, NEW statement]

These are the rules the audio code already obeys (spec 16; ADR-544, ADR-872, ADR-5614), stated as the DSP graph's
contract. The build changes add tests for each.

1. **The audio thread never allocates, locks, blocks or recurses.** All DSP runs inside kira tracks and the existing
   Regia effects (convolution, granular, path DSP) built ahead of time [REG]. Modulation adds *no* audio-thread code
   at all in v1: it only writes the tween handles the mixer already has.
2. **Topology changes rebuild, never rewire.** Adding, removing, moving or bypassing an effect, adding or removing a
   send, and toggling a send's tap rebuild the affected bus tracks on the game thread through the
   `Audio::set_bus_layout` path; playing voices stop and emitters restart at their next sync [REG, ADR-8354]. The
   panel warns before a rebuild that will stop voices (the play world's active voice count is already reported) and
   counts rebuilds (`dsp_rebuilds_total`).
3. **Continuous values slew on the game thread and cross as short tweens.** Modulation writes ride the same path as
   patch parameters: slewed targets handed to kira as short tweens, so the audio thread only interpolates [REG,
   ADR-5614]. The modulation evaluator runs once per game tick, never per audio block, at most `tick_hz` times per
   second (§ 4: 1..=240, default 60).
4. **Every modulation write is de-clicked.** Bus, filter and send targets slew over at least `DECLICK_FADE`
   (10 ms) [REG, ADR-544]; patch parameters use their own `smoothing_secs`.
5. **Bad numbers die at the boundary.** Non-finite or out-of-range modulated values are replaced at the kira
   boundary exactly as ADR-872 does (a NaN in a filter state would survive forever); refusals are counted
   (`dsp_rejected_values`), never panic. A modulator file with a non-finite field or a rate outside its range is
   refused at load with a code (§ 9), never at runtime.
6. **Modulators advance on game time.** LFO phase and stepped-random state advance by the `Update` delta (scaled
   time), so a paused game holds its modulation and a suspended output loses nothing; phases are not derived from
   the audio clock. Tests use fixed steps and virtual frames; no wall clock anywhere.
7. **A project without `config/audio_graph.ron` mixes bit for bit as before.** The modulation plugin is a no-op with
   no file: same samples, same voice behavior, same perf budget (pinned by test).
8. **Offline audition is deterministic.** Auditions run through the offline mixer (the render-out path,
   `Audio::render_offline`) with fixed frame counts and scripted inputs; the same document renders the same figures
   twice [REG renderer]. Nothing in the DSP graph may read the wall clock, a thread schedule or the GPU.

## 4. What is stored, and the format row

| Data | File | Format | Change |
|---|---|---|---|
| Bus tree, effect chains, sends, snapshots | `config/audio.ron` | `audio-buses` v1 [REG] | none — edited through the existing mixer ops |
| Patch parameters and layers | `<project>/*.audiopatch.ron` | `audiopatch` v3 [REG] | none — written with the runtime serializer |
| Modulators, modulations, canvas layout | `config/audio_graph.ron` | **`dsp-graph` v1 [NEW]** | new file, format batch 3 |

`dsp-graph` v1 (`AudioGraphDef`, parsed with `from_ron` before any typed field — the version is peeked first and
unknown fields are refused, as ADR-8553 requires of new formats):

```ron
(
    format_version: 1,
    tick_hz: 60,                        // modulation write cap, 1..=240, default 60
    modulators: [
        (name: "wind", lfo: Some((shape: Sine, rate_hz: 0.11, phase: 0.0))),
        (name: "loud_world", bus_meter: Some((bus: "World", figure: PeakDb,
                                              attack_secs: 0.05, release_secs: 0.4))),
    ],
    modulations: [
        (target: BusFilterCutoff(bus: "Ambience"), from: "wind",
         amount: 2200.0,                        // Hz per unit of modulator
         curve: Some([(-1.0, 0.2), (1.0, 1.8)])),  // polyline over the modulator value; identity when absent
        (target: SendLevel(bus: "Sfx", send: "Reverb"), from: "loud_world", amount: 3.0),
    ],
    layout: (                            // canvas state, content (shared), not user state
        nodes: { "bus:World": (x: 40.0, y: 120.0), "mod:wind": (x: -260.0, y: 90.0) },
        notes: [((x: -80.0, y: -40.0), "underwater wind bed")],
        view: "chain",                   // chain | free
        patches: { "audio/rover": { "motor": (x: 60.0, y: 20.0) } },  // layer node positions per patch
    ),
)
```

Rules: `format_version` above 1 is refused (`dsp_graph_newer_format`); modulator names unique and not blank (≤ 64
bytes, no control characters); every modulation's `from` names a modulator; every target names a bus, send route or
patch parameter that exists (a missing one is a validation error the editor shows and `dsp_unknown_*` for the agent);
a target may carry several modulations (they sum, § 2.3); at most 64 modulators and 256 modulations (the editor's
Add buttons and the agent refuse beyond); every number finite; `curve` points have increasing x. Control-rate
loops are legal and stable (a `bus_meter` modulator may even drive a target on the bus it listens to: each tick
reads the previous tick's meter), and the panel draws such loops with a badge.

**Format row (spec 12 § 4a, format batch 3, added with this spec):**

| Format | Change | Migrator | `upgrade-project` | Status |
|---|---|---|---|---|
| `dsp-graph` (`config/audio_graph.ron`) | new v1: control-rate modulators and modulations over the mixer and patches, plus the DSP graph canvas layout (spec 130, ADR-10313) | none (first version); a newer file is refused | yes (recognizes v1, refuses other versions) | built (ADR-10313) |

The row starts in `docs/formats/proposed-formats.ron`; the format change registers the live format (its
`format-hashes.ron` row, `docs/formats/audio-graph-ron.md` with the JSON schema and an example, a corpus fixture
`dsp-graph/v1.ron` and a fuzz target `dsp_graph_ron`) and removes the proposed row in the same commit. The maintainers run
`cargo xtask check-formats --update` and `cargo xtask manual`.

Editor preferences: none new (the panel keeps no state beyond the file; `view` is in the file).

## 5. The editor panel (`Panel::DspGraph`, module `regia_editor::dsp`)

Desktop only, following the graph-panel baseline (spec 67 § 1: document state in a world resource, `egui-snarl`
canvas via the shared graph kit, agent and panel edit the same document, every edit a snapshot command on the shared `UndoStack`, panel
capture for tests). Module layout: `dsp/doc.rs` (`DspGraphDoc` resource: the open `AudioGraphDef`, the mixer model it
reads, dirty flags per written file, selection), `panel.rs`, `mixer_view.rs`, `patch_view.rs`, `agent.rs`.

- **Canvas**: bus nodes with meters, send wires, effect slots (chain view) or effect nodes (free view), patch
  subgraphs (one tab per open patch), modulator nodes with a live value readout (the same 50 ms hop), modulation
  wires with their amount. Pan, zoom, box select, copy/paste of modulators as RON fragments, notes, reroutes.
- **Palette**: modulator kinds (with their fields as typed widgets, validation inline like spec 67 § 2.1), the
  layout's buses, the project's patches (asset picker). Dragging from a modulator output onto a bus node opens a
  target menu filtered to that bus's live targets.
- **Target inspector**: the selected modulation's amount, curve (small curve editor), smoothing readout, and the
  live value strip (base, each modulator's contribution, the summed target).
- **Run strip**: `dsp_rebuilds_total`, `dsp_rejected_values`, dropped modulations (a bus removed by hot reload), and
  the play/edit world the meters read (as the mixer dock reports).
- **Save**: **Write targets** writes only what changed, atomically (`write_atomic`): `config/audio_graph.ron` via
  `AudioGraphDef::to_ron`; chain/send/snapshot/fader edits through the mixer ops' save (`config/audio.ron`);
  edited patches via `AudioPatchDef::to_ron`. A file with no edits is never rewritten (byte-exact, as the cue
  editor promises). Outside changes (hot reload) follow spec 67 § 2.3: silent reload when clean, keep-mine/take-theirs
  when dirty.
- **Keyboard**: every control focusable; the panel is reachable whole from the keyboard (the mixer dock's rule).
- **Undo**: every panel or agent edit is one `EditorCommand` (a before/after snapshot of the touched modulators,
  modulations or layout entries); slider and curve drags coalesce; a patch edit and its file write are one entry.

## 6. Runtime (`regia_audio::dsp`, `DspGraphPlugin`)

- Loads `config/audio_graph.ron` at startup when present (the `regia` default plugins, like `config/audio.ron`); a
  missing file is silence (rule § 3.7), an unparseable or invalid file keeps the graph off with one warning naming
  the reason (the `config/audio.ron` behavior, ADR-5699).
- `DspSync` (`PostUpdate`/`AudioSync`, after `audio_sync` and `patch_binding_sync`, ADR-10768): advances modulators on game time,
  evaluates the combination law per target at ≤ `tick_hz`, slews, and writes the tween handles [REG handles]. Under
  a `tracing` span `audio.dsp_sync`; budget ≤ 0.05 ms for 64 modulators + 256 modulations on the desktop reference
  (measured by the runtime lane; a number, not a gate).
- Public API: `Audio::dsp_set(name, value)` (a `game_param` target), `Audio::dsp_state()` (the snapshot
  `audio.dsp_state` returns), `Audio::dsp_reload()` (hot reload of the file).
- Suspend/resume: modulator state is game-time phase and counters; it survives suspend untouched [REG semantics,
  pinned by test]. A take (render-out) or offline audition evaluates modulators on the same fixed steps, so renders
  are reproducible.
- Android: no new permissions, no JNI, no threads; builds and unit-tests on aarch64 like the rest of the crate.

## 7. Audition [REG renderer, NEW surface]

`editor.dsp_audition` renders a deterministic probe through the compiled graph with the offline mixer: `frames`
(1..=480 000, default 480 000 ≈ 10 s at 48 kHz), a probe input (silence, a −6 dBFS 440 Hz sine, or a named project
sound, all fixed-step), and the target list to tap. It returns per requested target the peak and RMS the existing
meter figures compute, plus the render's sample hash (and on the master the true peak, dBTP, the render check
path reports). The same request twice gives the same figures (pinned by test). The audition does not touch the
play world, does not need a GPU, and ends preview loops and patches that are already playing, exactly as a mixdown
does (ADR-8052).

## 8. Agent protocol surface

Editor extension methods (page `book/agents/dsp-graph.md`; `book/COVERAGE.md` rows inside the method table — added
by the build changes, which also set the final names if a name moves, per the ADR-7752 planned-names rule):

| Method | Class | Params | Result |
|---|---|---|---|
| `editor.dsp_open` | read | `{ path? }` | opens the panel (no `path`: the mixer view of `config/audio.ron`); `{ graph_hash, modulators, modulations, errors }` |
| `editor.dsp_new` | assets | `{ path? }` | creates `config/audio_graph.ron` (or the given project path) with an empty graph; fails if it exists (`dsp_file_exists`) |
| `editor.dsp_get` | read | `{}` | the document: modulators, modulations, layout keys, dirty flags, validation errors, live values (play world when running) |
| `editor.dsp_edit` | edit_scene | `{ ops: [...] (≤ 512) }` | ops: `add_modulator {kind, name, fields}`, `remove_modulator {name}`, `set_modulator {name, fields}`, `add_modulation {target, from, amount, curve?}`, `remove_modulation {index}`, `set_amount {index, amount}`, `set_curve {index, points}`, `add_note {text, at}`, `move_node {key, at}`, `set_view {chain\|free}`, `mixer_*` (the chain/send/snapshot ops of `editor.audio_mixer_chain`/`_send`/`_snapshot`, forwarded), `patch_set {patch, ops}` (layer/parameter edits through the current patch serializer). One undo entry per call; `{ graph_hash, errors }` |
| `editor.dsp_compile` | read | `{}` | validation only: `{ ok, errors: [{code, message, target?, modulator?}], diff: [{file, bytes_written}] }` — the dry run of Write targets, writes nothing |
| `editor.dsp_save` | assets | `{}` | Write targets; `{ written: [{path, bytes}], untouched: [path] }` |
| `editor.dsp_audition` | read | `{ frames?, probe?, taps: [...] }` | § 7; `heavy` |
| `editor.dsp_capture` | read | `{ panel: canvas\|inspector, out? }` | PNG via the existing UI capture (as `editor.procgen_capture`) |
| `audio.dsp_state` | read | `{}` | runtime: every modulator's value, every target's base/sum/value, counters (`dsp_rebuilds_total`, `dsp_rejected_values`, `dropped`), `tick_hz`, `loaded` |
| `audio.dsp_set` | play | `{ name, value }` | sets a `game_param` modulator (clamped finite; `dsp_unknown_modulator`) |

Error codes (lowercase ascii, digits and `_`, documented on the page; `F0002` invalid params unless noted):

`dsp_graph_newer_format`, `dsp_graph_parse_failed`, `dsp_file_exists`, `dsp_no_document`, `dsp_io_failed`,
`dsp_unknown_bus`, `dsp_unknown_send`, `dsp_unknown_patch`, `dsp_unknown_layer`, `dsp_unknown_param`,
`dsp_unknown_modulator`, `dsp_unknown_target`, `dsp_param_not_live`, `dsp_bad_value`, `dsp_bad_name`,
`dsp_too_many_modulators`, `dsp_too_many_modulations`, `dsp_curve_not_sorted`, `dsp_editor_only`,
`dsp_audition_mixer_down`, `dsp_bad_probe`.

## 9. Validation (one pass, all errors at once)

The document validates before any write and on open: modulator names unique/valid; `from` resolvable; targets
resolve against the live bus tree and patch set (a patch that is not spawned now still validates against its file);
no modulation count over the caps; numbers finite; curves sorted; `tick_hz` in range. Errors are
`{code, message, modulator?, target?}`; the panel draws them as badges and the agent returns them (compile and
edit both).

## 10. Performance

- Panel frame cost ≤ 2 ms with a 200-node document on the desktop reference (span `editor.dsp_panel`).
- `DspSync` ≤ 0.05 ms at the § 6 caps (span `audio.dsp_sync`); the number is recorded in `docs/perf-log.md`, not a
  gate.
- Audition renders offline at ≥ 10× real time on the desktop reference (informational; not a gate).
- A project with no graph file pays one empty system in `PostUpdate`; the test pins that it writes no tween and
  evaluates nothing when no file loaded (the span stays closed), not a time bound.

## 11. Platforms

Editor: Linux, Windows, macOS (testing). Runtime (`regia_audio::dsp`): all three shipping targets; nothing in it is
desktop-only, no new permissions, suspend-safe by rule § 3.6. The Android check (`cargo ndk -t arm64-v8a check`) is
part of every build change.

## 12. Plan (v0.8 changes, item F; briefs `queue/staged/v08/8175-*.job` to `8179-*.job`)

M2 needs M1; M3 and M4 may run in parallel once M2 lands; M5 last. About 20 work hours in all.

| Lane | Hours | Depends on | Builds |
|---|---|---|---|
| M1 `v08-dsp-format` | 4-5 | the v0.7.0 tag / integ-v08 base | § 4 `AudioGraphDef` (parse, serialize, validate, version peek, unknown-field refusal), the `dsp-graph` row registered (corpus `dsp-graph/v1.ron`, fuzz `dsp_graph_ron`, `upgrade-project` row, `docs/formats/audio-graph-ron.md`, format-hashes entry), spec 12 § 4a status move |
| M2 `v08-dsp-runtime` | 4-5 | M1 | § 3, § 6 `DspGraphPlugin`, `DspSync`, `Audio::dsp_set/dsp_state/dsp_reload`, `audio.dsp_state`/`audio.dsp_set` + `book/agents/dsp-graph.md` + COVERAGE rows; bit-for-bit no-file test, fixed-step LFO series, allocation-free audio thread, boundary replacement, suspend/resume, Android check |
| M3 `v08-dsp-editor` | 5-6 | M2 | § 5 the panel (chain and free views, palette, inspector, undo, hot reload, save flow), `editor.dsp_open/new/get/edit/compile/save` + errors, capture; byte-exact save tests, undo round trips |
| M4 `v08-dsp-audition` | 3-4 | M2 | § 7 audition (offline renderer, taps, figures, sample hash), `editor.dsp_audition`; determinism tests |
| M5 `v08-dsp-e2e` | 3-4 | M3, M4 | § 8 end to end through the agent (build a wind-on-Ambience graph and a patch edit, save, reload, PIE meter deltas counted in editor ticks), the `samples/audio_lab` DSP page, guide page, the v0.8 acceptance rows recorded in `docs/progress.md` |

## 13. Out of scope / follow-ups

Each row below is parked under O-SPECOUT (ADR-10625) unless it names a lane or says it is built:

- Per-voice or per-layer DSP chains *inside* a patch (a patch layer's own effect chain) — needs an `audiopatch` v3
  and audio-thread work; not in v0.8.
- User code nodes (a formula or script node) — cleanroom-risky and unbounded; not planned.
- Audio-rate modulation (sample-accurate automation) — the sequencer and its audio sections own sample-accurate
  timing; modulation here is control-rate by design.
- Widening the live-target set (reverb/delay/compressor/distortion/convolution parameters as tweenable handles) —
  each handle needs its own de-click rule; listed for the owner, not scheduled.
- Adding/removing buses on the canvas (the dock owns tree topology in v1).
- Sidechain compression as a node (the compressor effect exists; a `bus_meter` → `bus_volume` modulation covers the
  control-rate ducking case).
- Multi-user editing of the graph (parked with all co-editing work, spec 19 § 10.16).

## 14. Provenance

Regia's own design over Regia's existing systems (the bus layout, snapshots, patches, meter taps, offline renderer
and the egui-snarl graph panels). Public sources for the borrowed conventions:

- The node-graph-with-control-rate-parameters model: W3C, *Web Audio API* (a public W3C Recommendation; the
  `AudioNode` graph and the control-rate `AudioParam` computation model — "the computed value of an AudioParam" and
  its list of inputs summed then clamped) — the shape of § 2.3's combination law. <https://www.w3.org/TR/webaudio/>
- Real-time safety rules (no allocation, locks or blocking on the audio thread; prepare changes ahead and swap):
  Ross Bencina, *Real-time Audio Programming 101: Time Waits for Nothing* (public article).
  <https://www.rossbencina.com/code/real-time-audio-programming-101-time-waits-for-nothing>
- Game-thread command/tween handoff to the mixer: kira's public documentation (MIT; `Tween` and command queues —
  the library Regia already builds on, ADR-5614's pattern). <https://docs.rs/kira/latest/kira/>
- One-pole attack/release followers and exponential smoothing: Julius O. Smith, *Introduction to Digital Filters*
  (public online book, ccrma.stanford.edu/~jos/filters/). Waveform generators (sine/triangle/saw/square) are
  standard signal-generation textbook material; stepped noise from a seeded sequence follows the patch granular
  layer's seeded-jitter precedent (ADR-7226, in-tree).
- Editor UX follows the in-tree graph panels (matgraph, procgen, logic graph; egui-snarl) — their own ADRs and
  provenance rows record those designs.

One provenance row (design record, "spec only — implementation rows land with the code") is appended to
`docs/provenance.md` with this spec.

### Public-page citations

- <https://www.w3.org/TR/webaudio/>
- <https://www.w3.org/TR/webaudio/#AudioParam>
- <https://www.rossbencina.com/code/real-time-audio-programming-101-time-waits-for-nothing>
- <https://docs.rs/kira/latest/kira/>
- <https://ccrma.stanford.edu/~jos/filters/OnePole.html>

## 15. Project decisions

None blocking. Questions recorded for the plan's decision 4 (due 2026-12-09):

1. Keep the DSP graph in v0.8 "complete": answered yes (O-WAVE2, ruled 2026-11-23, ADR-10625 point 4).
2. Modulators on game time (this spec) or on the audio clock (musical-phase-locked LFOs, needs audio-thread
   evaluation or clock-read handoff — a larger lane). Default here: game time.
3. Whether widening the live-target set (§ 13) is wanted in v0.8 at all.

## 16. Shared canvas projection (FX-04, ADR-14366)

The DSP panel uses the shared graph kit (spec 19 § 10.10). Its editor model projects the Audio Mixer model, the open DSP document, and the selected patch into the nodes and wires the canvas needs. Mixer controls use the existing mixer commands and their global undo. The mixer projection has bus, send-bus and modulator nodes. Chain view lists ordered effects on their bus. Free view expands the effects into inline nodes and retains their bus and slot for edits. Sends and control routes retain their authored endpoints and values. Bus meters use the existing mixer meter taps.

`editor.audio_mixer_chain { op: "move", bus, index, to, to_bus? }` moves an effect between ordinary mixer buses when `to_bus` names a different bus. `to` is the destination insertion slot and may equal the destination chain length. Both chains change in one global undo entry, with the effect's parameters and bypass state intact.

The patch projection has parameter and layer nodes plus an output for the patch bus. Separate wires carry volume, pitch and filter polylines. Crossfade and one-shot trigger dependencies have their own wire kinds. Graph identities are local to the view. The patch view uses declaration indices to distinguish repeated labels and resolves parameter references by declaration name. Wires with unresolved endpoints are omitted from the canvas, while the source document retains its values for diagnosis. The patch projection is prepared from the definition during asset open, so reading the view never scans assets or reloads the file.

The format in § 2.2 is now `audiopatch` v3 (ADR-10469). Inspecting a patch reports the stored version and does not rewrite it. Older supported bodies can be read in the canvas. An explicit upgrade is required before editing older versions, and any eventual write uses `AudioPatchDef::to_ron` at the current frozen version. Newer or undecodable bodies remain available as inspector diagnostics.

`editor.dsp_canvas { view?: "mixer" | "patch" }` is a read method. Mixer is the default and follows the DSP document's chain/free presentation when one is open. Patch reads the asset already selected through `editor.audio_patch_open` or `editor.open_asset`. The method does not modify the document, view selection or undo stack.

## 17. DSP Graph dock (ADR-15103)

Opening a `.audiopatch.ron` asset focuses the DSP Graph dock. The dock draws the mixer projection and the open patch on the shared node canvas. Pan, zoom, selection, framing and reroute points are view state: they are not written into the document and they are not undo entries. A node move uses the DSP document command. A patch parameter or layer edit uses `editor.audio_patch_edit`. That method requires `upgrade` before it writes an older file, and the write uses the current serializer. Opening a patch does not migrate and does not write. A clean document whose file changed on disk is replaced in memory with no undo entry. A dirty document keeps its edits until the user takes the other copy, and that replace is one undo entry. Node buttons, zoom and the check-file actions are keyboard controls. Theme scale sizes the meter bars. `editor.capture_panel` with `dsp_graph` draws this dock. A Content Browser double-click uses the same open. When the stored version is older than the current serializer and the body can be edited, the dock shows Upgrade patch. Activating it is `editor.audio_patch_edit` with `upgrade` true, one global undo entry, and then parameter and layer edits save.
