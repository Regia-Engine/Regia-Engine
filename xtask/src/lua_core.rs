// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask check-lua-core` (ADR-16218): keeps `regia_script_lua` hostable by a game that owns
//! its simulation. Two parts:
//!
//! 1. The no-ECS dependency assertion over `cargo tree -p regia_script_lua --no-default-features --features <dialect>`
//!    ([`crate::layers::check_lua_core_tree`]; `check-layers` runs it too). The normal + build tree
//!    only: the dev-dependencies link the ECS but do not turn the `ecs` feature back on.
//! 2. The library, the `game_owned_world` example and the crate's tests built and run without the
//!    `ecs` feature (the tests that need it declare `required-features` or `cfg(feature = "ecs")`).

/// Script VMs checked independently, each with the ECS adapter disabled.
pub const DIALECTS: [&str; 2] = ["lua51", "luau"];

/// Add the single VM feature required by mlua to a standalone build or dependency query.
pub fn with_dialect<'a>(args: &[&'a str], dialect: &'a str) -> Vec<&'a str> {
    let mut selected = args.to_vec();
    selected.extend(["--features", dialect]);
    selected
}

/// Check the resolved shipping dependency tree for each VM without unifying their features.
pub fn check_trees(root: &std::path::Path) -> anyhow::Result<Vec<String>> {
    let (package, args) = crate::layers::LUA_CORE_TREE;
    let mut errors = Vec::new();
    for dialect in DIALECTS {
        let tree = crate::graph::Graph::tree_with_args(root, package, &with_dialect(args, dialect))?;
        for error in crate::layers::check_lua_core_tree(&tree) {
            errors.push(format!("{dialect}: {error}"));
        }
    }
    Ok(errors)
}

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
    fn both_vms_are_checked_without_the_ecs_adapter() {
        assert_eq!(DIALECTS, ["lua51", "luau"]);
        for args in std::iter::once(crate::layers::LUA_CORE_TREE.1).chain(COMMANDS.iter().map(|c| c.0)) {
            for dialect in DIALECTS {
                let command = with_dialect(args, dialect);
                assert_eq!(&command[..args.len()], args);
                assert!(command.contains(&"--no-default-features"));
                assert_eq!(&command[args.len()..], &["--features", dialect]);
            }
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
