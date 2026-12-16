# Pipeline manifest (v1)

New family (ADR-14654), suffix `.rpman`, registry `pipeline-manifest`. A manifest lists the GPU
pipelines one run created, so a later launch on the same device, driver and build can create them
before its first frame. It is a cache: a file that does not match the running device or build is
dropped with a reason, never migrated or partly read.

## Layout

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | Magic `RPMF` |
| 4 | 4 | Format version, little-endian `u32` (1) |
| 8 | 8 | Body length in bytes, little-endian `u64` (at most 64 MiB) |
| 16 | 32 | BLAKE3 hash of the body |
| 48 | body length | UTF-8 RON body |

Nothing may follow the body. The loader checks, in order: the header length, the magic, the
version, the declared length, the exact file length, the hash, the RON parse and then the key.

## Body

```ron
(
    key: (
        backend: "Vulkan",
        vendor: 4318,
        device: 9988,
        driver: "NVIDIA",
        driver_info: "580.1",
        wgpu: "30",
        engine: "0.9.0",
        shaders: "0123456789abcdef",
    ),
    entries: [
        (
            kind: "forward_set",
            key: "format=Rgba16Float;encode=false;double_sided=false;samples=1",
            site: "crates/regia_render/src/frame/pipelines.rs:10:5",
            desc: "stage=render;label=Some(\"forward\")",
            tags: ["boot"],
            created: 1,
            first_frame: 0,
            last_frame: 3,
        ),
    ],
)
```

`key` names what the recorded pipelines depend on: the graphics backend, the adapter's PCI vendor
and device ids, the driver name and version text, the wgpu major version, the engine version and a
hash of the engine's shader sources. A load with the running device's key refuses a file where any
field differs (`key_mismatch`, naming the first differing field).

Each entry is one distinct pipeline: `kind` (below), `key` (the typed variant key for keyed kinds,
empty otherwise), `site` (the creating source location), `desc` (a canonical text of the pipeline
descriptor: stage, label, entry points, targets, primitive, depth and multisample state), `tags`
(the tags active when it was created), `created` (how many times the run created it, saturating),
and the first and last frame it was created in.

Kinds this version writes: `pipeline` (a raw-device creation: only the site is known), `render`,
`compute` (with descriptor text, including sites that pass no pipeline cache), `forward_set`, `gpu_driven_color`, `gpu_driven_depth`,
and `frame` (ADR-14836): one distinct frame configuration the renderer drew, with `created` 0 and
empty `site` and `desc`; its `key` is a RON frame recipe (target format and size, frame flags, the
directional and local lights, the quality, post and fog settings as `Debug` text, and one shape per
distinct mesh material and draw) that a replay draws before the window opens. Its fields are not part
of the format's fingerprint: a recipe that does not parse is skipped by the replay (`unreadable`),
not by the loader. A loader skips an entry of a kind it does
not know and counts it (`skipped_unknown`); the other entries still load. RON ignores unknown
fields, so a later version can add fields; a change to an existing field's meaning bumps the version.

## Versions and migration

v1 is the first version. There is no migrator: a manifest is rebuilt by recording a run, so a file
of another version is refused (`unsupported_version`) and the launch builds without it.
`regia upgrade-project` does not read manifests.

## Reject codes

`truncated`, `bad_magic`, `unsupported_version`, `too_large`, `trailing_bytes`,
`checksum_mismatch`, `malformed`, `key_mismatch`, `io`.

Corpus: [`corpus`](../../crates/regia_agent/tests/fixtures/format-corpus/pipeline-manifest/v1.rpman).
Fuzz target: `pipeline-manifest` in `regia_agent` (decode, re-encode, round trip).
Runtime and agent behavior: [pipeline manifest](../../book/agents/pipeline-manifest.md).
