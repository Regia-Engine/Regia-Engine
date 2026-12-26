// SPDX-License-Identifier: MPL-2.0
//! Luau-only behavior (ADR-15578): the interrupt budget, the read-only sandbox, syntax Lua 5.1
//! does not accept, and the binding type-check. Compiled only with `--features luau`.

#![cfg(feature = "luau")]

use regia_script_lua::{
    DIALECT, LUAU_NATIVE_CODEGEN, LuaErrorCode, LuaLimits, LuaMods, NoWorld, SANDBOX_MODE, ScriptValue,
    regia_api_definitions, type_check,
};

fn name_is(value: &str, expected: &str) -> bool {
    value == expected
}

fn limits_no_watchdog() -> LuaLimits {
    LuaLimits {
        max_call_millis: 0,
        ..LuaLimits::default()
    }
}

fn run(limits: LuaLimits, chunk: &str) -> regia_script_lua::RunOutcome {
    LuaMods::new(1, limits)
        .run_chunk(&mut NoWorld, None, chunk)
        .expect("scratch state")
}

fn eval(chunk: &str) -> ScriptValue {
    let outcome = run(LuaLimits::default(), chunk);
    assert!(outcome.ok, "{chunk}: {:?}", outcome.error);
    outcome.results.into_iter().next().unwrap_or_default()
}

fn eval_bool(chunk: &str) -> bool {
    match eval(chunk) {
        ScriptValue::Bool(value) => value,
        other => panic!("{chunk}: {other:?}"),
    }
}

#[test]
fn interrupt_budget_stops_a_counter_loop_without_the_watchdog() {
    let chunk = "local n = 0 while true do n = n + 1 end";
    let outcome = run(limits_no_watchdog(), chunk);
    assert!(!outcome.ok, "the loop finished: {outcome:?}");
    let error = outcome.error.expect("an error");
    assert_eq!(error.code, LuaErrorCode::InstructionBudget, "{error}");
}

#[test]
fn readonly_libraries_reject_writes_and_nested_state_stays_writable() {
    assert!(!eval_bool("return pcall(function() math.sin = nil end)"));
    assert!(!eval_bool(
        "return pcall(function() rawset(math, 'sin', nil) end)"
    ));
    assert_eq!(
        eval("local ok = pcall(function() regia.note = 1 end) return ok and regia.note"),
        ScriptValue::Number(1.0)
    );
    assert!(!eval_bool(
        "return pcall(function() local mt = getmetatable('') mt.__index.rep = function() return 'escaped' end end)"
    ));
    assert_eq!(
        eval("regia.state.x = 1 return regia.state.x"),
        ScriptValue::Number(1.0)
    );
    assert!(eval_bool("return math.sin(0) == 0"));
    assert!(eval_bool("return os == nil and debug == nil and io == nil"));
    assert!(eval_bool(
        "return buffer == nil and bit32 == nil and utf8 == nil and vector == nil"
    ));
}

#[test]
fn continue_compound_assignment_and_types_run() {
    let chunk = "local n = 0 for i = 1, 3 do if i == 2 then continue end n += i end return n";
    assert_eq!(eval(chunk), ScriptValue::Number(4.0));
    let typed = "local function f(x: number): number return x end return f(2)";
    assert_eq!(eval(typed), ScriptValue::Number(2.0));
}

#[test]
fn dialect_constants_and_the_binding_report() {
    assert!(name_is(DIALECT, "luau"));
    const {
        assert!(!LUAU_NATIVE_CODEGEN);
    }
    assert!(name_is(SANDBOX_MODE, "readonly"));
    let definitions = regia_api_definitions();
    assert!(definitions.contains("export type Regia"), "{definitions}");
    assert!(definitions.contains("find:"), "{definitions}");
    let report = type_check("return regia.nope(1)");
    assert!(report.checked, "{report:?}");
    assert_eq!(report.dialect, "luau");
    assert_eq!(report.analyzer, "bindings");
    assert!(
        report
            .errors
            .iter()
            .any(|error| error.code == "lua_unknown_binding"),
        "{report:?}"
    );
}
