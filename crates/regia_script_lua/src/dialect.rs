// SPDX-License-Identifier: MPL-2.0
//! The script dialect this build speaks, and the binding stub used as a type-check report
//! (ADR-15578). Luau's analyzer is not linked: the report compiles the chunk as text and checks
//! `regia.NAME(...)` calls against the host bindings.

use crate::error::LuaErrorCode;
use crate::sandbox::{self, LuaLimits};

/// The dialect this binary speaks. Lua 5.1 is the default feature; `luau` replaces it.
#[cfg(feature = "luau")]
pub const DIALECT: &str = "luau";
/// The dialect this binary speaks. Lua 5.1 is the default feature; `luau` replaces it.
#[cfg(not(feature = "luau"))]
pub const DIALECT: &str = "lua51";

/// Luau native code generation. Stays off: the `luau` feature does not enable `luau-jit` or
/// `luau-codegen`, so the VM never compiles a chunk to native code.
pub const LUAU_NATIVE_CODEGEN: bool = false;

/// How library tables are frozen. `"libraries"` removes the host libraries and leaves the rest
/// writable (Lua 5.1). `"readonly"` marks the library tables read-only after the host API is
/// installed (Luau); `regia.state` stays a writable nested table.
#[cfg(feature = "luau")]
pub const SANDBOX_MODE: &str = "readonly";
/// How library tables are frozen. `"libraries"` removes the host libraries and leaves the rest
/// writable (Lua 5.1). `"readonly"` marks the library tables read-only after the host API is
/// installed (Luau); `regia.state` stays a writable nested table.
#[cfg(not(feature = "luau"))]
pub const SANDBOX_MODE: &str = "libraries";

/// One `regia.NAME(...)` binding: the inclusive argument range and the stub signature.
struct CallSpec {
    name: &'static str,
    min_args: u32,
    /// `None` is variadic (no upper bound).
    max_args: Option<u32>,
    signature: &'static str,
}

/// The calls `install_api` places on the `regia` table.
const CALLS: &[CallSpec] = &[
    CallSpec {
        name: "emit_vec3",
        min_args: 1,
        max_args: Some(5),
        signature: "(name: string, x: number?, y: number?, z: number?, target: any?) -> ()",
    },
    CallSpec {
        name: "positions",
        min_args: 1,
        max_args: Some(2),
        signature: "(entities: {any}, out: {any}?) -> ({any}, number)",
    },
    CallSpec {
        name: "set_positions",
        min_args: 2,
        max_args: Some(2),
        signature: "(entities: {any}, xyz: {any}) -> number",
    },
    CallSpec {
        name: "get_props",
        min_args: 3,
        max_args: Some(4),
        signature: "(entities: {any}, component: string, key: string, out: {any}?) -> ({any}, number)",
    },
    CallSpec {
        name: "set_props",
        min_args: 4,
        max_args: Some(4),
        signature: "(entities: {any}, component: string, key: string, values: {any}) -> number",
    },
    CallSpec {
        name: "spatial_index",
        min_args: 0,
        max_args: Some(1),
        signature: "(options: {cell: number?}?) -> any",
    },
    CallSpec {
        name: "shared_index",
        min_args: 0,
        max_args: Some(0),
        signature: "() -> any",
    },
    CallSpec {
        name: "query_batch",
        min_args: 2,
        max_args: Some(3),
        signature: "(index: any, spec: any, out: {any}?) -> ({any}, number)",
    },
    CallSpec {
        name: "on",
        min_args: 2,
        max_args: Some(2),
        signature: "(name: string, handler: (...any) -> ()) -> ()",
    },
    CallSpec {
        name: "component",
        min_args: 2,
        max_args: Some(2),
        signature: "(name: string, decl: any) -> ()",
    },
    CallSpec {
        name: "emit",
        min_args: 2,
        max_args: Some(3),
        signature: "(name: string, value: any, target: any?) -> ()",
    },
    CallSpec {
        name: "log",
        min_args: 0,
        max_args: None,
        signature: "(...any) -> ()",
    },
    CallSpec {
        name: "find",
        min_args: 1,
        max_args: Some(1),
        signature: "(name: string) -> any",
    },
    CallSpec {
        name: "spawn",
        min_args: 2,
        max_args: Some(2),
        signature: "(name: string, position: any) -> any",
    },
    CallSpec {
        name: "vec3",
        min_args: 0,
        max_args: Some(3),
        signature: "(x: number?, y: number?, z: number?) -> any",
    },
    CallSpec {
        name: "random",
        min_args: 0,
        max_args: Some(2),
        signature: "(a: number?, b: number?) -> number",
    },
    CallSpec {
        name: "snapshot",
        min_args: 0,
        max_args: Some(0),
        signature: "() -> any",
    },
    CallSpec {
        name: "rules",
        min_args: 0,
        max_args: Some(0),
        signature: "() -> any",
    },
    CallSpec {
        name: "command",
        min_args: 1,
        max_args: Some(2),
        signature: "(name: string, value: any?) -> (boolean, string?)",
    },
];

/// A `.d.luau` stub of the `regia` table, generated from `CALLS`.
///
/// The text is type-check-friendly for a Luau language server. This crate does not run
/// Luau's analyzer: [`type_check`] uses the names and the argument ranges only.
#[must_use]
pub fn regia_api_definitions() -> String {
    let mut out = String::from(
        "-- Generated from the regia host bindings (ADR-15578).\n\
         -- Name and arity checks only; this file is not executed.\n\
         \n\
         export type Regia = {\n\
         \tapi_version: number,\n\
         \tstate: { [string]: any },\n\
         \tauthority: string,\n\
         \ttune: { dial: (options: any) -> (), get: (id: string) -> any },\n",
    );
    for call in CALLS {
        out.push('\t');
        out.push_str(call.name);
        out.push_str(": ");
        out.push_str(call.signature);
        out.push_str(",\n");
    }
    out.push_str("}\n");
    out
}

/// One problem [`type_check`] found. `code` is `lua_syntax`, `lua_unknown_binding`, `lua_arity`
/// or `lua_too_large`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeCheckError {
    /// Protocol code (`lua_syntax`, `lua_unknown_binding`, `lua_arity`, `lua_too_large`).
    pub code: &'static str,
    /// What failed.
    pub message: String,
    /// 1-based line in the chunk.
    pub line: u32,
}

/// The type-check report for one chunk. The chunk is compiled and not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeCheckReport {
    /// [`DIALECT`].
    pub dialect: &'static str,
    /// The chunk was small enough to compile. A chunk past the size cap is `false`.
    pub checked: bool,
    /// Always `"bindings"`: the check is the generated stub, not a separate analyzer.
    pub analyzer: &'static str,
    /// [`regia_api_definitions`].
    pub definitions: String,
    /// Problems, in source order. Empty when the chunk compiled and every `regia` call matched.
    pub errors: Vec<TypeCheckError>,
}

/// Compiles `source` as text and checks `regia.NAME(...)` calls against the host bindings.
///
/// Nothing in the chunk runs. Lua 5.1 has no type checker; the same binding check still runs,
/// and [`TypeCheckReport::analyzer`] stays `"bindings"`.
#[must_use]
pub fn type_check(source: &str) -> TypeCheckReport {
    let definitions = regia_api_definitions();
    if source.len() > crate::MAX_CHUNK_BYTES {
        return TypeCheckReport {
            dialect: DIALECT,
            checked: false,
            analyzer: "bindings",
            definitions,
            errors: vec![TypeCheckError {
                code: LuaErrorCode::TooLarge.code(),
                message: format!("chunk is at most {} bytes", crate::MAX_CHUNK_BYTES),
                line: 1,
            }],
        };
    }
    let limits = LuaLimits {
        max_call_millis: 0,
        ..LuaLimits::default()
    };
    let state = match sandbox::new_state(&limits) {
        Ok(state) => state,
        Err(error) => {
            return TypeCheckReport {
                dialect: DIALECT,
                checked: false,
                analyzer: "bindings",
                definitions,
                errors: vec![TypeCheckError {
                    code: error.code.code(),
                    message: error.message,
                    line: 1,
                }],
            };
        }
    };
    let mut errors = Vec::new();
    if let Err(error) = sandbox::load_text(&state.lua, source, "typecheck") {
        let message = error.to_string();
        let line = syntax_line(&message);
        errors.push(TypeCheckError {
            code: "lua_syntax",
            message,
            line,
        });
    }
    errors.extend(binding_errors(source));
    TypeCheckReport {
        dialect: DIALECT,
        checked: true,
        analyzer: "bindings",
        definitions,
        errors,
    }
}

/// The first `:N:` in a compiler message, or 1.
fn syntax_line(message: &str) -> u32 {
    let bytes = message.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            let rest = &message[i + 1..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0
                && rest.as_bytes().get(digits) == Some(&b':')
                && let Ok(line) = rest[..digits].parse::<u32>()
                && line > 0
            {
                return line;
            }
        }
        i += 1;
    }
    1
}

fn binding_errors(source: &str) -> Vec<TypeCheckError> {
    let mut errors = Vec::new();
    let mut i = 0;
    let mut line = 1u32;
    while i < source.len() {
        if let Some(next) = skip_trivia(source, i) {
            line += newlines(&source[i..next]);
            i = next;
            continue;
        }
        let Some((ch, next)) = next_char(source, i) else {
            break;
        };
        if ch == '\n' {
            line += 1;
            i = next;
            continue;
        }
        if is_ident_start(ch) {
            let (ident, after) = read_ident(source, i);
            let boundary = i == 0 || prev_char(source, i).is_none_or(|c| !is_ident_continue(c));
            if boundary
                && ident == "regia"
                && let Some(call) = regia_call(source, after)
            {
                line += newlines(&source[after..call.open]);
                if let Some(error) = call_error(&call.name, call.args, line) {
                    errors.push(error);
                }
                i = call.open + 1;
                continue;
            }
            i = after;
            continue;
        }
        i = next;
    }
    errors
}

struct FoundCall {
    name: String,
    args: u32,
    /// Byte index of the `(` that opens the call.
    open: usize,
}

/// `regia . name (` starting at `i` (just after the word `regia`), when the dots and the name
/// are separated only by whitespace.
fn regia_call(source: &str, mut i: usize) -> Option<FoundCall> {
    i = skip_ws(source, i);
    if source.as_bytes().get(i) != Some(&b'.') {
        return None;
    }
    i = skip_ws(source, i + 1);
    let (name, after) = read_ident(source, i);
    if name.is_empty() {
        return None;
    }
    i = skip_ws(source, after);
    if source.as_bytes().get(i) != Some(&b'(') {
        return None;
    }
    let (args, _) = call_arity(source, i);
    Some(FoundCall { name, args, open: i })
}

fn call_error(name: &str, args: u32, line: u32) -> Option<TypeCheckError> {
    let Some(spec) = CALLS.iter().find(|call| call.name == name) else {
        return Some(TypeCheckError {
            code: "lua_unknown_binding",
            message: format!("regia.{name} is not a host call"),
            line,
        });
    };
    let over = spec.max_args.is_some_and(|max| args > max);
    if args < spec.min_args || over {
        let range = match spec.max_args {
            Some(max) if max == spec.min_args => format!("{}", spec.min_args),
            Some(max) => format!("{} to {max}", spec.min_args),
            None => format!("at least {}", spec.min_args),
        };
        return Some(TypeCheckError {
            code: "lua_arity",
            message: format!("regia.{name} takes {range} arguments, the call has {args}"),
            line,
        });
    }
    None
}

/// Arguments of the call whose `(` is at `open`. A comma at depth 1 separates arguments. A
/// trailing comma does not add an empty argument. Strings and comments hide commas and brackets.
fn call_arity(source: &str, open: usize) -> (u32, usize) {
    let mut i = open + 1;
    let mut depth = 1u32;
    let mut args = 0u32;
    let mut content = false;
    while i < source.len() && depth > 0 {
        if let Some(next) = skip_trivia(source, i) {
            if is_string_open(source, i) {
                content = true;
            }
            i = next;
            continue;
        }
        let Some((ch, next)) = next_char(source, i) else {
            break;
        };
        match ch {
            '(' | '{' | '[' => {
                depth += 1;
                content = true;
                i = next;
            }
            ')' | '}' | ']' => {
                if depth == 1 && ch == ')' {
                    if content {
                        args += 1;
                    }
                    return (args, next);
                }
                depth = depth.saturating_sub(1);
                i = next;
            }
            ',' if depth == 1 => {
                if content {
                    args += 1;
                }
                content = false;
                i = next;
            }
            ch if ch.is_whitespace() => i = next,
            _ => {
                content = true;
                i = next;
            }
        }
    }
    (args, i)
}

fn is_string_open(source: &str, i: usize) -> bool {
    matches!(source.as_bytes().get(i), Some(b'"' | b'\'' | b'['))
}

/// A comment or a string starting at `i`, and the index just past it.
fn skip_trivia(source: &str, i: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if i >= bytes.len() {
        return None;
    }
    match bytes[i] {
        b'"' | b'\'' => Some(skip_short_string(source, i)),
        b'[' => skip_long_bracket(source, i),
        b'-' if bytes.get(i + 1) == Some(&b'-') => Some(skip_comment(source, i)),
        _ => None,
    }
}

fn skip_comment(source: &str, i: usize) -> usize {
    if let Some(end) = skip_long_bracket(source, i + 2) {
        return end;
    }
    let bytes = source.as_bytes();
    let mut j = i;
    while j < bytes.len() && bytes[j] != b'\n' {
        j += 1;
    }
    j
}

fn skip_short_string(source: &str, i: usize) -> usize {
    let bytes = source.as_bytes();
    let quote = bytes[i];
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => {
                j += 1;
                if j < bytes.len() {
                    j += 1;
                }
            }
            b if b == quote => return j + 1,
            _ => j += 1,
        }
    }
    source.len()
}

/// A long bracket `[=*[` ... `]=*]` starting at `i`, when `i` points at the opening `[`.
fn skip_long_bracket(source: &str, i: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let mut eqs = 0usize;
    let mut j = i + 1;
    while bytes.get(j) == Some(&b'=') {
        eqs += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'[') {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b']' {
            let mut k = j + 1;
            let mut seen = 0usize;
            while bytes.get(k) == Some(&b'=') {
                seen += 1;
                k += 1;
            }
            if seen == eqs && bytes.get(k) == Some(&b']') {
                return Some(k + 1);
            }
        }
        j += 1;
    }
    Some(source.len())
}

fn skip_ws(source: &str, mut i: usize) -> usize {
    while let Some((ch, next)) = next_char(source, i) {
        if !ch.is_whitespace() {
            break;
        }
        i = next;
    }
    i
}

fn read_ident(source: &str, i: usize) -> (String, usize) {
    let Some((ch, mut j)) = next_char(source, i) else {
        return (String::new(), i);
    };
    if !is_ident_start(ch) {
        return (String::new(), i);
    }
    let mut name = String::new();
    name.push(ch);
    while let Some((ch, next)) = next_char(source, j) {
        if !is_ident_continue(ch) {
            break;
        }
        name.push(ch);
        j = next;
    }
    (name, j)
}

fn next_char(source: &str, i: usize) -> Option<(char, usize)> {
    let ch = source[i..].chars().next()?;
    Some((ch, i + ch.len_utf8()))
}

fn prev_char(source: &str, i: usize) -> Option<char> {
    source[..i].chars().next_back()
}

fn newlines(text: &str) -> u32 {
    text.bytes().filter(|b| *b == b'\n').count() as u32
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_ident_continue(ch: char) -> bool {
    is_ident_start(ch) || ch.is_ascii_digit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_table_matches_the_running_host() {
        let chunk = r#"
            local names = {}
            for name, value in pairs(regia) do
                if type(value) == "function" then table.insert(names, name) end
            end
            table.sort(names)
            return table.concat(names, ",")
        "#;
        let result = crate::LuaMods::new(1, LuaLimits::default())
            .run_chunk(&mut crate::NoWorld, None, chunk)
            .expect("inspect the host");
        assert!(result.ok, "{:?}", result.error);
        let mut expected: Vec<_> = CALLS.iter().map(|call| call.name).collect();
        expected.sort_unstable();
        assert_eq!(result.results, [crate::ScriptValue::String(expected.join(","))]);
    }

    #[test]
    fn batch_and_spatial_calls_check_in_both_dialects() {
        let report = type_check(
            r#"
            regia.emit_vec3("event", 0, 1, 2)
            regia.positions({}, {})
            regia.set_positions({}, {})
            regia.get_props({}, "unit", "team")
            regia.set_props({}, "unit", "team", {})
            regia.query_batch(regia.shared_index(), {})
            regia.query_batch(regia.spatial_index({cell = 1}), {}, {})
            "#,
        );
        assert!(report.checked && report.errors.is_empty(), "{report:?}");
        let wrong = type_check("regia.query_batch(regia.shared_index(1))");
        assert_eq!(wrong.errors.len(), 2, "{wrong:?}");
        assert!(wrong.errors.iter().all(|err| err.code == "lua_arity"));
    }

    #[test]
    fn native_codegen_stays_off() {
        const {
            assert!(!LUAU_NATIVE_CODEGEN);
        }
    }

    #[test]
    fn the_dialect_name_is_one_of_the_two_protocol_values() {
        // `&str` equality is not a stable const operation here, and a direct
        // `assert!(DIALECT == ...)` is a constant assertion. The helper is not const.
        assert!(dialect_name_is_protocol(DIALECT));
        assert!(sandbox_mode_is_protocol(SANDBOX_MODE));
    }

    fn dialect_name_is_protocol(name: &str) -> bool {
        name == "lua51" || name == "luau"
    }

    fn sandbox_mode_is_protocol(mode: &str) -> bool {
        mode == "readonly" || mode == "libraries"
    }

    #[test]
    fn definitions_name_every_host_call() {
        let text = regia_api_definitions();
        assert!(text.contains("api_version: number"));
        assert!(text.contains("state: { [string]: any }"));
        for call in CALLS {
            assert!(text.contains(call.name), "{}", call.name);
        }
    }

    #[test]
    fn a_plain_return_checks_clean_and_a_broken_chunk_is_a_syntax_error() {
        let clean = type_check("return 1");
        assert!(clean.checked);
        assert!(clean.errors.is_empty(), "{:?}", clean.errors);
        assert_eq!(clean.analyzer, "bindings");
        assert_eq!(clean.dialect, DIALECT);
        let broken = type_check("return (");
        assert!(broken.checked);
        assert!(
            broken.errors.iter().any(|e| e.code == "lua_syntax"),
            "{:?}",
            broken.errors
        );
    }

    #[test]
    fn binding_checks_ignore_strings_and_comments_and_count_arguments() {
        let codes = |source| {
            binding_errors(source)
                .into_iter()
                .map(|e| (e.code, e.message))
                .collect::<Vec<_>>()
        };
        assert!(codes("return regia.find('crate')").is_empty());
        assert!(codes("return regia.log()").is_empty());
        assert!(codes("return regia . vec3 ( 1 , 2 )").is_empty());
        assert!(codes("-- regia.nope(1)\nreturn 1").is_empty());
        assert!(codes("return regia.log(\"regia.nope(1)\")").is_empty());
        assert!(codes("return regia.log([[regia.nope(1)]])").is_empty());
        let unknown = codes("return regia.nope(1)");
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].0, "lua_unknown_binding");
        let arity = codes("return regia.find()");
        assert_eq!(arity[0].0, "lua_arity");
        let extra = codes("return regia.emit(1, 2, 3, 4)");
        assert_eq!(extra[0].0, "lua_arity");
        let state = codes("return regia.state()");
        assert_eq!(state[0].0, "lua_unknown_binding");
        let trailing = codes("return regia.spawn('a', 1,)");
        assert!(trailing.is_empty(), "{trailing:?}");
        let nested = codes("return regia.log(regia.nope(1))");
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].0, "lua_unknown_binding");
    }

    #[test]
    fn a_chunk_past_the_cap_is_not_checked() {
        let source = "x".repeat(crate::MAX_CHUNK_BYTES + 1);
        let report = type_check(&source);
        assert!(!report.checked);
        assert_eq!(report.errors[0].code, "lua_too_large");
    }
}
