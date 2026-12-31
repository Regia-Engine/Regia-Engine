# Regia patches to intel_tex_2 0.5.0 (MIT/Apache-2.0, upstream Traverse-Research/intel-tex-rs-2)

Portions ported from intel_tex_2 (https://github.com/Traverse-Research/intel-tex-rs-2), version 0.5.0, the Rust
bindings of the ISPC Texture Compressor. Copyright (c) 2019 Graham Wihlidal. MIT/Apache-2.0; used under MIT.
The vendored copy is the published crate: `src/` with its prebuilt ISPC kernel archives (byte for byte the published
ones), `build.rs`, `README.md` and the licence texts in `LICENSE-MIT` and `LICENSE-APACHE`.

Upstream links prebuilt kernels named after the target and publishes none for FreeBSD, so a FreeBSD link fails with
`could not find native static library kernelx86_64-unknown-freebsd`. Changes (each marked `Regia patch` in the source):

1. `build.rs`, `src/lib.rs`: `x86_64-unknown-freebsd` links `libkernelx86_64-unknown-linux-gnu.a`, the archive of the BC
   and ETC1 kernels. Both systems use ELF objects and the System V x86-64 calling convention, and the archive imports
   only `abort`, `memcpy` and `puts`, which the FreeBSD C library provides. The ASTC module is not built there: its
   objects import the GNU C++ runtime and the glibc assertion function. Regia encodes ASTC with `ctt-astcenc`. Every
   other target builds as upstream does.

`cargo test -p regia_asset_pipeline --test bc_kernel_symbols` reads the archive and fails when an object is not an
x86-64 ELF object or imports anything beyond those three functions. On an upgrade: drop the patch if upstream publishes
FreeBSD kernels, otherwise replace the archives, run that test and re-apply it.

ADR: ADR-16069.
