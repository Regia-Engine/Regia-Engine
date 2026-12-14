# Notify map RON (v1)

New family in format batch 4 (ADR-11403), suffix `.notifymap.ron`, registry `notify-map`.
It does not change a clip, montage, graph, or sidecar. `format_version` is required;
versions other than 1 and unknown fields are refused. No earlier versions exist.
The loader checks the version before decoding the typed body, so a newer file
names its version and requests an engine upgrade even when its layout has changed.
`regia upgrade-project` recognizes the suffix and refuses unsupported versions.

The root holds `format_version: 1` and `rows`. At most 256 rows and 256 KiB of text.
Each row requires `match` and `action`; optional fields default to `socket: None`,
`offset: (0.0, 0.0, 0.0)`, `cooldown: 0.0`, `max_distance: None`, `lod_max: None`.
Names are nonempty, at most 256 bytes. Match is case-sensitive, exact or one trailing
`*` (including `*` for every notify). All numbers must be finite. Cooldown and
maximum distance are nonnegative; projection distance and shake radius are positive.

Actions: `Sound(event: "name", bus: None)`, `Vfx(system: "name", attach: false)`,
`Decal(decal: "name", project_down_m: 1.0)`,
`CameraShake(preset: "impact", radius: 10.0)`, `Event(name: "gameplay_name")`.
Event rows refuse sockets, nonzero offsets, distance and LOD filters.
The fingerprint includes root fields, row fields and each action payload.

Corpus: [`corpus/notify-map/v1.ron`](corpus/notify-map/v1.ron).
Fuzz target: `notify_map_ron` in `regia_agent` (parse, validate, serialize, round trip).
Runtime and agent behavior: [notify bindings](../../book/agents/notify-bindings.md).
