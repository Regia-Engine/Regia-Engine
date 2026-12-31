# Hover drive audio

Put a patch at `assets/audio/hover-drive.audiopatch.ron` to give every local or networked hover
hull its drive sound. The default plugins install the reader. A custom host installs
`AudioPlugin` and `HoverDriveAudioPlugin`. Patch sound paths are relative to the project's
assets directory or mount. Packaged sounds can resolve from the cooked asset manifest. Registered sound names and procedural `.loopgen.ron` sources also resolve.
The [example drive patch](../../crates/regia_framework/tests/fixtures/hover-drive/assets/audio/hover-drive.audiopatch.ron)
contains a crossfaded loop set, brightness filter and a rate-triggered surge using test tones.

## Author the response

A scene can place the generic body with `SceneHoverHull` and a distinct `DetHoverId`. The
optional `HoverDriveSound` component configures its sound. See the [authored scene](../../crates/regia_framework/tests/fixtures/hover-drive/craft.level.ron). Set `patch` to choose a different
asset or to the empty string to silence that craft. `energy` defaults to 1, attack
`spool_up_secs` to 0.18 seconds, release `spool_down_secs` to 0.45 seconds and `range_m`
to 300 meters. A zero spool time responds immediately. Bind a patch's `energy` input to a
numeric component or resource field to follow a battery or another energy supply. Attached patches
read these bindings after the committed hull step, including during fixed-step catch-up.

| Parameter | Source and units |
|---|---|
| `energy` | Available energy, 0–1. |
| `thrust` | Combined forward and strafe command magnitude, limited to 1. Remote hulls expose their replicated on/off thrust and emit from the interpolated pose. |
| `load` | Estimated 0–1 load, highest at full thrust and low speed. |
| `airspeed` | Hull velocity magnitude in m/s in still air. A reflected binding can supply wind-relative speed. |
| `spool` | Smoothed drive speed, 0–1. Demand is energy times thrust. |
| `pitch` | Source rate, 0.5–2.0. Use a pitch curve mapping the endpoints to themselves. |
| `loudness` | Linear level, 0–1. Map to dB on a volume curve. |
| `brightness` | Normalized filter control. Map to Hz on a filter curve. |

Declare the controls the patch uses. Zero ordinary parameter smoothing exposes the model's own
time constants. For a surge, declare a signed rate of `thrust` with `smoothing_secs: 0.05`,
and use a `Rising` one-shot threshold of 5 units/s. A one-second linear ramp peaks around
1 unit/s. A step from zero to full thrust crosses the threshold once.

## Listen and inspect

The default camera bridge follows the rig's mode for a hover hull. First person seats the camera
in that hull. Chase, overhead or free view of that hull hears from the camera. For a custom rig,
set a cockpit listener's `ListenerCoupling.vehicle` to the craft entity. The drive then arrives on
the direct hull path with unity Doppler. Use the reflected resource `AudioListenerFollow::ExteriorCamera`
for an outside view. The active camera supplies position and velocity and releases the seated contact.
`audio.listener_info` reports the active listener. Restoring `ActiveCamera` lets explicit listener
components take precedence again.

Send `{"method":"audio.patch_state"}`. Match `patches[].entity` to the craft's entity bits.
`drive` gives the unfiltered source inputs and current source outputs. `parameters[]`
gives each declared value, target and derivative source. Select layers with
`fired_this_tick > 0` to find successful triggers during the last fixed control tick.
`fired` is cumulative over the layer's lifetime. Read `hearing.direct`, `gain`, `pan`,
`doppler` and `cutoff_hz` to inspect the path at the last mixer sync. The layer's reported
pitch is its authored source pitch. Multiply by `hearing.doppler` for the listener's ratio.

`audio.patch_state` requires read permission. `F0013` means the audio plugin is absent.
`audio.patch_trigger` auditions a one-shot with play permission and reports `patch_unknown`
for an unknown patch or layer, and `patch_not_one_shot` for a different layer kind.
