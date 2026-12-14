# DSP Graph

Panel id: `dsp_graph`.

The **DSP Graph** tab edits `config/audio_graph.ron`, the project's control-rate modulation graph: **modulators**
(a constant, an LFO, a seeded random step, a bus meter, a patch parameter or a game parameter) and **modulations**
that route a modulator onto a live mixer target (a bus volume, a bus filter cutoff, a send level or a patch
parameter). Use it to make a bus breathe with the wind, duck a send when a meter rises, or let a game value
drive a filter, without writing code. Depth: [DSP graph (agents)](../../agents/dsp-graph.md),
[Audio](../audio.md), [Audio mixer](audio-mixer.md).

## Opening it

An agent brings the tab forward with `editor.layout_apply {"open": "dsp_graph"}`; **View ▸ Reset layout** brings
it back if you closed it. The Command Palette command is `window.open_dsp_graph` (no default key).

## Walk-through: wind on the Ambience bus

The game reads the graph when it starts (`regia::DefaultPlugins` installs the DSP graph runtime). A filter cutoff
target needs a low-pass or high-pass on the bus: add one on the Ambience bus's chain in the
[Audio Mixer](audio-mixer.md) first and click **Save layout**.

1. Click **New**. The panel shows the path `config/audio_graph.ron *`; nothing is written yet.
2. In the add row under **Modulators**, pick `lfo`, type the name `wind` and click **Add modulator**. The new row
   has the LFO's shape and rate fields: set the rate to `0.11` Hz for a slow gust.
3. In the add row under **Modulations**, pick `bus_filter_cutoff`, type `Ambience` as the bus, pick `wind` as the
   source, set the amount (in Hz for a cutoff, for example `2200`) and click **Add modulation**. The row reads
   `wind → bus_filter_cutoff(Ambience)`.
4. Click **Compile**. The strip shows the graph hash and **no issues**, or each issue with its code (a bus that
   `config/audio.ron` lacks, a patch parameter no patch declares, a loop of patch parameters).
5. Click **Write targets** to save. It writes `config/audio_graph.ron` only when the compile is clean.
6. Press Alt+P to play. The game loads the saved file, and the Ambience low-pass sweeps with the wind.

To change the depth later, drag the modulation's amount, click **Write targets** again and play again. Untick a modulation to keep it in the file without it doing anything; the game runs
the graph as if it were not there.

Every edit is one undo step (Ctrl+Z), whether it came from the panel or an agent.

## Check it without listening

`editor.dsp_audition` renders a probe tone through the graph with the offline mixer and reports levels and a
hash of the output ([Audition](../../agents/dsp-graph.md#audition)). The same graph, probe and steps always give
the same hash, and `audio_lab`'s `render_dsp_page` offline take gives that hash too (a live real-time frame steps
by `time.delta_secs()` rather than `n / 48_000`, so its hash differs; see ADR-12525). After a save, `audio.dsp_state` in the running game reports the same `graph_hash` as the save.

The `audio_lab` sample has a DSP page that does this end to end: `audio_lab --headless --project <dir>` loads
`<dir>/config/audio.ron` and `<dir>/config/audio_graph.ron`, plays a 440 Hz probe on the Ambience bus, and logs how
many fixed frames moved the Ambience values the graph writes. Its test `agent_wind_on_ambience` builds the walk-through
above through the agent methods, saves it, auditions it, and checks that the sample's runtime take has the
audition's hash, before and after an edit of the amount ([DSP page](../../agents/dsp-graph.md#the-audio_lab-dsp-page)).

## Actions

| Action | Control / key | Agent method |
|---|---|---|
| Open a graph | **File** path, **Open** | `editor.dsp_open` |
| Start a new graph | **New** | `editor.dsp_new` |
| Add, change or remove a modulator | **Add modulator**, the row's fields, **Remove** | `editor.dsp_edit` (`add_modulator`, `set_modulator`, `remove_modulator`) |
| Add a modulation, set its amount, clear its curve, enable or remove it | **Add modulation**, the row's amount, **Clear curve**, the check box, **Remove** | `editor.dsp_edit` (`add_modulation`, `set_amount`, `set_curve`, `set_enabled`, `remove_modulation`) |
| Set the view or the tick rate | **View** `chain` / `free`, **Tick rate** | `editor.dsp_edit` (`set_view`, `set_tick_hz`) |
| Add a note | **Add note** | `editor.dsp_edit` (`add_note`) |
| Compile | **Compile** | `editor.dsp_compile` |
| Save | **Write targets** | `editor.dsp_save` |
| Audition | none | `editor.dsp_audition` |
| Undo | Ctrl+Z | `editor.undo` |

Every control is reachable with Tab and operated with Enter or Space; number fields take typed text and the
arrow keys.
