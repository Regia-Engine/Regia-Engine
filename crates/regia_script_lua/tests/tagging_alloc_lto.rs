// SPDX-License-Identifier: MPL-2.0
//! A Lua host evaluating its prelude with [`TaggingAllocator`] as the global allocator
//! (ADR-16223). Built with thin LTO and one codegen unit, the allocator's `dealloc` is inlined
//! into mlua's chunk loading (`Chunk::eval` builds `"return " + source` in a `Vec<u8>` and frees
//! it). An unchecked header layout there let LLVM prove the rest of the free unreachable and emit
//! a trap (SIGILL). The release-profile CI step runs this binary with `lto = "thin"` and
//! `codegen-units = 1`; the debug build runs it too, where it checks the same paths without the
//! inlining.

use mlua::{Lua, Value};
use regia_core::memory::{self, Subsystem, TaggingAllocator, TraceConfig};
use regia_script_lua::{LuaLimits, LuaMods, ModFiles, NoWorld};

#[global_allocator]
static ALLOC: TaggingAllocator = TaggingAllocator::system();

/// A prelude in the shape a script host runs before any mod: statements (not an expression, so
/// `eval` first tries `return <prelude>`, frees that buffer, and falls back to the plain chunk).
const PRELUDE: &str = "
local rawget, setmetatable = rawget, setmetatable
regia_prelude = { version = 1, names = {} }
function regia_prelude.strict(t)
    return setmetatable(t, { __index = function(_, k) error('unknown field ' .. tostring(k), 2) end })
end
for i = 1, 64 do regia_prelude.names[i] = 'name_' .. i end
";

#[test]
fn a_lua_state_evaluates_its_prelude_under_the_tagging_allocator() {
    assert!(memory::tagging_allocator_present());
    let lua = Lua::new();
    let _scope = memory::enter(Subsystem::Gameplay);
    lua.load(PRELUDE).exec().expect("the prelude runs");
    // `eval` goes through `Chunk::to_expression`: an expression and a statement list, each at
    // many lengths so the `"return " + source` buffer is freed at many capacities.
    for n in 0..512_usize {
        let pad = " ".repeat(n);
        let value: Value = lua
            .load(format!("{pad}#regia_prelude.names + {n}"))
            .eval()
            .expect("an expression evaluates");
        assert_eq!(value.as_integer(), Some(64 + n as i64));
        let () = lua
            .load(format!("{pad}local x = {n}; regia_prelude.last = x"))
            .eval()
            .expect("a statement list evaluates");
    }
    let last: i64 = lua.load("regia_prelude.last").eval().expect("reads back");
    assert_eq!(last, 511);
}

#[test]
fn the_traced_allocator_frees_mlua_chunk_buffers_cleanly() {
    memory::arm_trace(TraceConfig::default());
    let lua = Lua::new();
    for n in 0..256_usize {
        let pad = "-- pad\n".repeat(n % 17);
        let value: i64 = lua
            .load(format!("{pad}{n} * 2"))
            .eval()
            .expect("an expression evaluates");
        assert_eq!(value, n as i64 * 2);
    }
    drop(lua);
    memory::disarm_trace();
}

#[test]
fn a_mod_host_loads_and_runs_chunks_under_the_tagging_allocator() {
    let manifest = r#"(format_version: 1, id: "prelude", name: "prelude", version: "1.0.0", entry: "main.lua", api_version: 1)"#;
    let mut mods = LuaMods::new(7, LuaLimits::default());
    let files = ModFiles::from_map([
        ("luamod.ron".to_owned(), manifest.to_owned()),
        ("main.lua".to_owned(), PRELUDE.to_owned()),
    ]);
    assert_eq!(mods.load(files, &mut NoWorld).expect("the mod loads"), "prelude");
    for n in 0..64 {
        let outcome = mods
            .run_chunk(&mut NoWorld, None, &format!("return {n} + 1"))
            .expect("a scratch chunk runs");
        assert!(outcome.ok, "{:?}", outcome.error);
    }
}
