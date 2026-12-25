// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask check-lua-core` (ADR-16218): keeps `regia_script_lua` hostable by a game that owns
//! its simulation. Two parts:
//!
//! 1. The no-ECS dependency assertion over `cargo tree -p regia_script_lua --no-default-features`
//!    ([`crate::layers::check_lua_core_tree`]; `check-layers` runs it too). The normal + build tree
//!    only: the dev-dependencies link the ECS but do not turn the `ecs` feature back on.
//! 2. The library, the `game_owned_world` example and the crate's tests built and run without the
//!    `ecs` feature (the tests that need it declare `required-features` or `cfg(feature = "ecs")`).

/// The cargo runs of the check, with what each proves (for the failure line).
pub const COMMANDS: &[(&[&str], &str)] = &[
    (
        &[
            "check",
            "--locked",
            "-p",
            "regia_script_lua",
            "--no-default-features",
            "--lib",
            "--example",
            "game_owned_world",
        ],
        "regia_script_lua and its game-owned world example build without the ecs feature",
    ),
    (
        &[
            "test",
            "--locked",
            "-p",
            "regia_script_lua",
            "--no-default-features",
            "--lib",
            "--test",
            "game_owned_world",
            "--test",
            "parallel",
        ],
        "the unit tests, the game-owned match and the parallel tick tests run without the ecs feature",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_builds_regia_script_lua_without_default_features() {
        for (args, what) in COMMANDS {
            assert!(args.contains(&"--no-default-features"), "{what}: {args:?}");
            assert!(
                args.windows(2).any(|w| w == ["-p", "regia_script_lua"]),
                "{what}: {args:?}"
            );
            assert!(args.contains(&"--locked"), "{what}: {args:?}");
            assert!(
                !args.contains(&"--features"),
                "{what}: no feature may come back on"
            );
        }
    }

    #[test]
    fn the_check_builds_the_example_and_runs_its_test() {
        let example = COMMANDS
            .iter()
            .any(|(a, _)| a[0] == "check" && a.windows(2).any(|w| w == ["--example", "game_owned_world"]));
        let test = COMMANDS
            .iter()
            .any(|(a, _)| a[0] == "test" && a.windows(2).any(|w| w == ["--test", "game_owned_world"]));
        assert!(example && test, "{COMMANDS:?}");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .join("crates/regia_script_lua");
        assert!(root.join("examples/game_owned_world.rs").is_file());
        assert!(root.join("tests/game_owned_world.rs").is_file());
    }
}
