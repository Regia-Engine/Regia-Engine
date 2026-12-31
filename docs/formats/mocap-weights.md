# `<name>.mocapweights.ron` (approved network weights, v1)

Read by the video motion capture import (`regia_asset_pipeline::video_mocap::weights`, ADR-17670). The
manifest lists the networks the import may load. The engine ships no weight file: the user points at one,
and it is used only when its SHA-256 is the one pinned here. The built-in manifest is
`crates/regia_asset_pipeline/src/video_mocap/weights.ron`; a request may name another one with
`weights_manifest`. Registered in `cargo xtask check-formats` (`mocap-weights`). No earlier version exists.

```ron
(
    version: 1,
    networks: [
        (
            name: "example-detector",         // the name a request uses; unique
            kind: Detector,                   // Detector (picture to 2D points) or Lifter (2D points to 3D pose)
            license: "Apache-2.0",            // license of the weights
            sha256: Some("<64 lowercase hex digits>"), // None: not approved yet, cannot be loaded
            trained_on: [(name: "example pictures", license: "CC0-1.0")],
            shipped: false,                   // true once the file ships with the engine
            note: "free text",
        ),
    ],
)
```

- `name`, `kind` and `license` are required. Unknown fields are refused.
- Licenses of weights and of training data must be one of Apache-2.0, MIT, MIT-0, BSD-2-Clause,
  BSD-3-Clause, CC0-1.0, CC-BY-4.0, MPL-2.0.
- An entry that is pinned or ships must list its training data; one that ships must have a pin.
- Body models and data sets whose license forbids commercial use are refused by name, for the network as
  well as for its training data.
- A manifest is at most 256 KiB, a weight file at most 256 MiB. Every refusal is `mocap_weights`.
- Fuzzed by `mocap_weights_manifest_never_panics`; corpus `mocap-weights/v1.mocapweights.ron`.
