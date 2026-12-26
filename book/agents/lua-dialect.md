# Lua dialect

Script mods speak one dialect per build (ADR-15578, `docs/specs/84-lua-mods.md` § 19). Lua 5.1 stays the
default. Luau is the other dialect. The two do not build together.

## Which dialect a build speaks

| Build | Command |
|---|---|
| Lua 5.1 (default) | `regia` feature `lua`, or `regia_script_lua` with its default features |
| Luau | `regia` feature `luau` and not `lua`. On the crate: `cargo test -p regia_script_lua --no-default-features --features ecs,luau` |

Install [`LuaModsPlugin`](lua-mods.md) to register the `lua.*` methods. Check `agent.hello`
for the `lua_mods` capability before making calls. A host using `regia_script_lua` directly
enables the adapter with `--no-default-features --features lua51,ecs` or
`--no-default-features --features luau,ecs`. Without `ecs`, a game-owned world can still
use `DIALECT` and `type_check` from Rust.

Once registered, `lua.dialect` (permission `read`) reports the following fields even if the
world no longer contains the `LuaMods` resource. The `plugin` field tells you whether that
resource is present.

- `dialect` identifies the VM as `lua51` or `luau`.
- `native_codegen`: always `false`. The `luau` feature does not enable `luau-jit` or `luau-codegen`.
- `sandbox`: `libraries` on Lua 5.1 (the removed-library sandbox), `readonly` on Luau (library tables are
  read-only after the host API is installed; `regia.state` stays writable)

Enabling `lua` and `luau` together, or `lua51` and `luau` together, fails the build. `--all-features` is
not a valid build of `regia_script_lua`.

## Running a chunk

`lua.run` takes an optional `dialect` of `lua51` or `luau`. Omit it to run on the dialect this build
speaks. A different dialect returns `ok: false` and `error.code` `lua_dialect`, and the chunk is not run.
Any other string is `invalid_params`. If the registered handler finds no `LuaMods` resource and
`dialect` is omitted or matches this build, the result is `{ "plugin": false }`. When the handler
considers the chunk, the result includes `dialect`.

On Luau, `instruction_budget` counts interrupts, not VM instructions. An interrupt runs at a call or a
loop back-edge, and each one charges 1. `hook_interval` stays the Lua 5.1 hook spacing. A straight-line
chunk with no call and no loop may finish past the numeric budget. The watchdog (`max_call_millis`, `0`
is off) is the last resort.

Luau syntax that Lua 5.1 rejects includes `continue`, compound assignment (`+=`) and type annotations
(`local function f(x: number): number`). Scripts that stay inside the shared syntax run on both dialects.

## Type-check report

`lua.typecheck` (permission `read`) compiles `chunk` as text and does not run it. The analyzer is
`bindings` on both dialects: Luau's analyzer is not linked. `definitions` is the generated `.d.luau`
stub (`export type Regia`), from the same table the host installs. `ok` is true when `checked` is true
and `errors` is empty.

Direct calls include `emit_vec3`, `positions`, `set_positions`, `get_props`, `set_props`,
`spatial_index`, `shared_index` and `query_batch`. Nested calls such as `regia.tune.get(...)`
fall outside the direct-call check. The definitions describe the host side. Presentation
scripts cannot send `regia.command`.

## Error codes

| Code | When |
|---|---|
| `lua_syntax` | The chunk does not compile. |
| `lua_unknown_binding` | `regia.NAME(...)` names nothing the host installs. `regia.state(...)` is this code: `state` is a table. |
| `lua_arity` | The call's argument count is outside the binding's range. A trailing comma does not add an empty argument. |
| `lua_too_large` | The chunk is over the size cap. `checked` is false. |
| `lua_dialect` | `lua.run` named the other dialect. The chunk was not run. |

`lua_dialect`, `lua_syntax`, `lua_unknown_binding`, `lua_arity` and `lua_too_large` are lowercase
protocol codes.

## Example calls

```text
lua.dialect
lua.typecheck {"chunk": "return 1"}
lua.run {"chunk": "return 1", "dialect": "lua51"}
```
