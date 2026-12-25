# Regia patches to egui 0.36.2 (MIT OR Apache-2.0, upstream emilk/egui, `crates/egui/`)

Portions ported from egui (https://github.com/emilk/egui/tree/main/crates/egui), version 0.36.2.
Copyright (c) the egui authors. MIT OR Apache-2.0; used under MIT.
The complete vendored source distribution is under `vendor/egui/` (the crates.io archive of 0.36.2, sha256
`dc938cc27cd911415e1e4d151bc56ff9df063d8db081374e87aeb805ea74b2ba`, the checksum `Cargo.lock` held); the
licence texts are in `LICENSE.MIT` and `LICENSE.APACHE`. The root `Cargo.toml` points `[patch.crates-io] egui`
here, so `egui-wgpu`, `egui-winit` and the egui add-ons (`egui_dock`, `egui-snarl`, `egui_extras`, `egui_plot`,
`egui_kittest`, `transform-gizmo-egui`) all build this copy. Removed from the archive: `.cargo_vcs_info.json`,
`Cargo.toml.orig`, `Cargo.lock`, `.cargo-ok`. Added: `rustfmt.toml` (`disable_all_formatting`, as `vendor/naga`),
`LICENSE.MIT`, `LICENSE.APACHE` (the archive omits them; they are the standard MIT and Apache-2.0 texts).

The change below is a small, self-contained backport of the IME focus fix in the egui 0.37 development branch,
marked `Regia patch (ADR-15385)`. It does not change egui's public API.

## Keep the IME composition when focus is re-requested (E6)

`Memory::request_focus` always called `interrupt_ime`, so a widget that re-asserts its own focus on a later pass
(a field re-requesting focus while the user is mid-composition) dropped the in-progress IME composition.

Changes, in `src/memory/mod.rs`:

1. `request_focus` only interrupts the composition when focus actually moves (`self.focused() != Some(id)`);
   re-requesting the already-focused widget keeps the composition.

Test (`src/memory/mod.rs` `request_focus_keeps_the_ime_composition_when_focus_is_unchanged`): the first request
interrupts IME, and a second request for the same id does not (fails on base 0.36.2, passes on the patched copy).

Entries in `docs/decisions.md`: ADR-15385.
