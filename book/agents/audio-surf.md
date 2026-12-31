# Synthesized surf (agents)

Surf that follows the water you can see, with no samples (ADR-16501). Breaking
and foam from the shore, and bore events from a later swash step, drive one
synthesizer. A trade-wind bed sits under it and gusts slowly. The listener
distance mixes near grains against the far bed.

The session is `audio.surf` itself. These methods do not use the audio device.
`audio.surf_enable` inserts a `SurfSession` when the world has none. The engine
it creates runs at 48 kHz with seed 1. A session already in the world keeps its
rate and seed; the call only replaces the published configuration.

The direct engine setters clamp. These methods reject an out-of-range value
instead, so a bad call stays visible and changes nothing.

## Shore feed

`regia_terrain::water_body::surf_feed::shore_feed` returns breaker foam, shore
foam, distance and azimuth. Copy those fields onto `regia_audio::surf::ShoreBreak`
and push them. This crate does not depend on the audio crate. A later swash step
pushes `BoreEvent` values, already in sensor units, into the same engine. The
two feeds share the eight sectors. The units and ranges of every input and level are in
[Beach contracts](beach-contracts.md#surf-inputs).

## Methods

`audio.surf_enable` (mutating, permission `play`) publishes the configuration.
Omitted fields, and a null parameter object, take the defaults: `enabled` true,
`gain` 1, `voice_limit` 32, `steal` `"oldest"`.

```json
{ "method": "audio.surf_enable",
  "params": { "enabled": true, "gain": 1.0, "voice_limit": 32, "steal": "oldest" } }
→ { "enabled": true, "gain": 1.0, "voice_limit": 32, "steal": "oldest" }
```

- `enabled` is a boolean. A disabled block writes silence and does not advance the synth.
- `gain` is a finite number in 0..=4, applied to wind and surf together.
- `voice_limit` is an integer in 1..=320. The voice array is fixed; this is the admission cap.
- `steal` is `oldest`, `quietest`, `random`, or `none`. `none` refuses a grain that does not fit. The other three replace a voice.

`audio.surf_levels` (read-only, permission `read`) returns the last rendered block.
It does not synthesize one. Before the first render the near level is 0, the far
level is 1, and the wind, breaking, foam and swash levels are 0.

```json
{ "method": "audio.surf_levels", "params": {} }
→ { "enabled": true, "near": 0.0, "far": 1.0, "wind": 0.0,
    "breaking": 0.0, "foam": 0.0, "swash": 0.0 }
```

`audio.surf_voices` (read-only, permission `read`) returns the voice counts from
that same block: `active`, `cap`, `stolen`, `refused`, and `policy`.

```json
{ "method": "audio.surf_voices", "params": {} }
→ { "active": 0, "cap": 32, "stolen": 0, "refused": 0, "policy": "oldest" }
```

Pass `{}` or null. Any other parameter is an error.

## Errors

- `surf_bad_params` (`INVALID_PARAMS`): a parameter is missing a required shape,
  an unknown key is present, `gain` is non-finite or outside 0..=4, `voice_limit`
  is outside 1..=320, or `steal` is not `oldest`, `quietest`, `random`, or `none`.
  `audio.surf_levels` and `audio.surf_voices` also return it when given any field.
  Nothing is written.
- `surf_unavailable` (`NOT_FOUND`): `audio.surf_levels` or `audio.surf_voices`
  ran and the world has no `SurfSession`. Call `audio.surf_enable` first.
  `audio.surf_enable` creates the session, so a successful call does not return
  this code. The contract lists it on all three methods.

## Callback

`SurfEngine::render_block` is what the audio callback calls. It does not allocate
and it does not take a data-structure guard. Voices are capped and stolen by
`StealPolicy`. `reference_digest` renders a fixed offline script so a test can
pin the samples. The engine does not install itself on the device output; the
host calls `render_block` from its own callback after `publish`.
