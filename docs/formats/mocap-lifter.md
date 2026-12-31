# `<name>.mocaplift` (weights of the lifting network, v1)

Read by `regia_asset_pipeline::video_mocap::lift_net` (ADR-17670), written by `tools/mocap_lift_train.py`.
The network turns the 17 image points of one frame into 17 joint positions. No trained file ships with the
engine; the geometric lifter is the default. Registered in `cargo xtask check-formats` (`mocap-lifter`). No
earlier version exists.

All values are little endian.

| Bytes | Content |
|---|---|
| 4 | `RGML` |
| 4 | `u32` version, 1 |
| 4 | `u32` width `W`, 1 to 1024 |
| 4 | `u32` number of residual blocks `B`, 0 to 8 |
| rest | `f32` values, all finite: the input layer (51 to `W`), then two layers (`W` to `W`) per block, then the output layer (`W` to 51) |

Each layer is its weights, one row of inputs after the other for each output, then one bias per output. The
file length must match the header exactly. All layers but the last are followed by `max(0, x)`; a block adds
its result to its input. The input and output units are described in the module.

A file is used only when its SHA-256 is pinned in a weights manifest (`mocap-weights.md`). Every refusal is
`mocap_weights`. Fuzzed by `mocap_lifter_weights_never_panic`; corpus `mocap-lifter/v1.mocaplift`.
