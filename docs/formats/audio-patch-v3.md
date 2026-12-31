# Audio patch format — `.audiopatch.ron` v3

Published with ADR-10469 (KI-AU-023, ADR-10275 decision 5, `specs/16` § 3a). The current loader upgrades this shape to [version 4](audio-patch-v4.md). Version 1 files ([`audio-patch-v1.md`](audio-patch-v1.md),
frozen) and version 2 files ([`audio-patch-v2.md`](audio-patch-v2.md)) load through the
`v1 → v2 → v3` migrator. `regia upgrade-project` rewrites the version number in place (comments
and layout kept) after the loader has accepted the file.

Version 3 adds one field, on a parameter binding:

- `source`: `component` or `resource`. Omitted, it is `component` (every v2 binding).

`component` reads `component.field` on the entity that carries `AudioPatchSource`. `resource`
reads the same path on the reflected resource whose short type name is `component`. The target
is still `value * scale + offset`. A name that is both a component and a resource is
disambiguated by `source`.

A v2 file has no `source`, so its meaning does not change: the migrator only stamps the version.
A file that says `version: 2` (or `version: 1`) but sets `source: resource` is refused
("set `version: 3`"). A version above 3 is a load error naming the version.

The runtime type is `regia_audio::AudioPatchDef`; parse with `AudioPatchDef::from_ron`, save with
`AudioPatchDef::to_ron`. `PatchBindingSource` is the Rust enum (`Component`, `Resource`).

## Schema

Everything from v2 stays ([`audio-patch-v2.md`](audio-patch-v2.md)). `source` sits on the binding,
before `component`:

```ron
(
    version: 3,
    name: "cabin",
    parameters: [
        (
            name: "pressure",
            min: 0.0,
            max: 10.0,
            smoothing_secs: 0.0,
            binding: Some((
                source: resource,          // v3. Omit it, or write `component`, for the v2 read.
                component: "CabinPressure", // short type name of the reflected resource
                field: "kpa",
                scale: 1.5,
                offset: 1.0,
            )),
        ),
    ],
    layers: [(name: "hiss", sound: Some("audio/cabin/hiss.ogg"))],
)
```

## Rules

- **`source`.** `component` (the default) reads the field on the source entity's component.
  `resource` reads the reflected resource of that short name. bevy stores each resource as a
  component on a hidden resource entity; the binding system reads that value. A missing resource
  leaves the parameter's target where it is and warns once, the same as a missing component.
- **Agent string.** `audio.patch_state` reports `Component.field` for a component binding and
  `resource:Type.field` for a resource binding (`book/agents/audio-patch.md`).
- **Version handling.** Version 1 migrates to v2, then v2 stamps v3. A version above 3 is a load
  error naming the version. Smoothing stays on the game thread (ADR-10275 decision 5).

## Version history

| Version | Change | Migration |
|---|---|---|
| 1 | Loop and key-set layers, parameter curves (`audio-patch-v1.md`). | — |
| 2 | `binding`, `one_shot`, `granular` (ADR-7226). | Stamp the version; a v1 file using a v2 field is refused. |
| 3 | `source` on a binding: `component` or `resource` (ADR-10469). | Stamp the version; a v1 or v2 file that sets `source: resource` is refused. |
