# Regia patches to naga 30.0.1 (MIT OR Apache-2.0, upstream gfx-rs/wgpu, `naga/`)

Portions ported from naga (https://github.com/gfx-rs/wgpu/tree/trunk/naga), version 30.0.1.
Copyright (c) the gfx-rs developers. MIT OR Apache-2.0; used under MIT.
The complete vendored source distribution is under `vendor/naga/` (the crates.io archive of 30.0.1, sha256
`a616d2fb8c89516ac2723a581f69d6c18576046bed761bd6b305e5618e6ae130`, the checksum `Cargo.lock` held); the licence
texts are in `LICENSE.MIT` and `LICENSE.APACHE`. The root `Cargo.toml` points `[patch.crates-io] naga` here, so
wgpu-core and wgpu-hal build this copy too. Removed from the archive: `.cargo/` (upstream's xtask alias),
`.cargo_vcs_info.json`, `Cargo.toml.orig`, `Cargo.lock`, `.gitignore`, `.gitattributes`. Added: `rustfmt.toml`
(`disable_all_formatting`, as `vendor/kira` and `vendor/lewton`: `cargo fmt --all` reaches path dependencies).

Upstream 30.0.1 (and 30.0.2, whose SPIR-V backend is the same) decorates every struct member with `Offset` (plus
`ColMajor` / `MatrixStride` for matrices) and every array with `ArrayStride`, per type handle, whatever storage the
type lives in. The Vulkan rule `VUID-StandaloneSpirv-None-10684` forbids explicit layout on a Function or Private
variable's type. Engine WGSL avoids such variables (ADR-026, ADR-7587, ADR-7879), but naga's own
`rayQueryGet*Intersection` helper (`src/back/spv/ray/query.rs`) declares a Function variable of the
`RayIntersection` struct, so every module that reads an intersection broke the rule (ADR-7879 (3), KI-RN-036).

Changes, all in `src/back/spv/`, each marked `Regia patch (ADR-10117)`:

1. `mod.rs`: a `Writer::explicit_layout_types` set.
2. `writer.rs` `collect_explicit_layout_types`: before the types are written, the set gets every type reachable
   (struct members, array and binding-array elements) from a global variable whose address space is neither
   `Function` nor `Private` (uniform, storage, immediate, workgroup, handle, task and ray payloads). Workgroup
   types keep their layout as before (the ADR-135 warnings are unchanged).
3. `writer.rs` `write_type_declaration_arena`: an array outside the set gets no `ArrayStride`, a struct outside it
   no member `Offset` / `ColMajor` / `MatrixStride` (its member names are still written with `WriterFlags::DEBUG`).

Each type handle keeps one id, so a type is decorated everywhere or nowhere: a type a buffer reaches and a Function
variable also uses keeps its layout and is still reported by the engine's layout scan, as before. The HLSL, MSL,
GLSL and WGSL writers and the front ends are unchanged. A naga bump re-applies the patch on the new source, or drops
it once upstream writes Function/Private types without explicit layout (gfx-rs/wgpu#7696).
## The `links` key and API level (ADR-14772)

`Cargo.toml` carries `links = "regia_naga"` and `build.rs` prints `cargo:api=1`, each marked
`Regia patch (ADR-14772)`. Cargo hands the value to direct dependents' build scripts as `DEP_REGIA_NAGA_API`;
upstream naga has no `links` key, so the variable is missing in a build that took naga from crates.io (a game
whose root `Cargo.toml` lacks the engine's `[patch.crates-io]` table). `regia_render`'s build script reads it,
sets `cfg(regia_vendored_naga)` and stops such a native build unless its `upstream-wgpu-hal` feature is on.
Level 1 means the SPIR-V fix above. A naga bump re-applies both lines; the API level rises when a later patch
adds something `regia_render` calls.

Entries in `docs/decisions.md`: ADR-10117, ADR-14772.
