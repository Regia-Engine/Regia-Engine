# Hot-reload facade

The public `regia` crate is a facade over one copy of the engine (spec 20 § 1, ADR-015, ADR-15801).
The umbrella crate is `regia_internal`. `regia_dylib` re-exports that umbrella. The reload protocol
is unchanged: [Game-code hot reload (agents)](hot-reload.md) (`agent.hot_reload`,
`editor.code_status`). This page is the link seam, not a second reload method.

## Link modes

| Feature | What it links | `hot_reload_facade_link` |
|---|---|---|
| `link-static` (default; also implied by `client` and `server`) | `regia_internal` | `"static"` |
| `hot-reload` | `regia_dylib` | `"dynamic"` |
| both | `regia_dylib` only. The static crate is not linked. | `"dynamic"` |

`hot-reload` does not name the editor. Add it on top of the features the launcher already uses.
`--no-default-features --features hot-reload` alone does not enable `client` or `server`, and the
umbrella then refuses to compile.

`hot_reload_runtime_global` is the address of one private static in `regia_internal`.
`hot_reload_runtime_owner` is `"regia_internal"`. A second linked copy of the umbrella would report
a different address. `std::any::type_name` of a type defined in the umbrella starts with
`regia_internal::`.

Every artifact that links `regia_dylib` must be built with `-C prefer-dynamic`, and the toolchain's
`lib/rustlib/<target>/lib` directory must be on `LD_LIBRARY_PATH` (Linux) or `PATH` (Windows). The
editor still refuses a game library that has a static `std`.

## Script fields

`ReflectScript` requires `Script + PartialReflect` and defaults `reflect_script` and
`reflect_script_mut` to `downcast_reflect::<Self>` and `downcast_reflect_mut::<Self>` (ADR-15877).
Both `#[derive(Script)]` and hand-written `ReflectScript` implementations therefore keep their
reflected fields across a hot reload without manually forwarding the two accessors.

The accessors check the concrete `TypeId` through `Any`, so an instance of another type (such as a
previous library build of the same type path) is refused with `None`. A script type that
intentionally wants to be rebuilt with default fields may override `reflect_script` and
`reflect_script_mut` to return `None`.

## What this seam does not do

The editor's `hot-dylib` feature still links `regia` and still names `regia_app`, `regia_core` and
`regia_ecs` on its own. That is a separate link, not a second runtime token inside the facade.

An in-process swap into a launched standalone or Android game is not built. Those processes still
relaunch through the save slot `code-reload` ([Game-code hot reload (agents)](hot-reload.md)).

No new error code. Refusals stay the codes on the hot-reload page (`hot_reload_no_game`,
`hot_reload_busy`, and the `editor.code_status` error states).
