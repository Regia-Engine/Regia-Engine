// SPDX-License-Identifier: MPL-2.0
//! Exactly one script dialect. mlua builds one VM per compilation (ADR-15578).

fn main() {
    let lua51 = std::env::var_os("CARGO_FEATURE_LUA51").is_some();
    let luau = std::env::var_os("CARGO_FEATURE_LUAU").is_some();
    if lua51 == luau {
        panic!(
            "regia_script_lua needs exactly one of the features `lua51` (default) or `luau`; \
             enabling both, or neither, does not build"
        );
    }
}
