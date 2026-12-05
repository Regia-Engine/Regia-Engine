// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask check-server-build` (spec 76 § 2; ADR-11115): the headless builds compile.
//!
//! The dedicated-server build of the sample compiles, and so do the two crates a hub, a dedicated
//! server or a net-only crate depends on, each built alone so the workspace's default features do
//! not unify in: `regia_platform` without its `window` feature (no `has_window` cfg; a partner game found
//! a window-only re-export without the cfg, 48b2d85a43), and `regia_net` with only `ecs` (which
//! pulls `regia_platform` with its default features off). `preflight` runs the check.

/// The cargo runs of the check, with what each proves (for the failure line).
pub const COMMANDS: &[(&[&str], &str)] = &[
    (
        &[
            "check",
            "--locked",
            "-p",
            "dedicated_server",
            "--no-default-features",
            "--features",
            "server",
        ],
        "the server build does not compile (spec 76 § 2)",
    ),
    (
        &[
            "check",
            "--locked",
            "-p",
            "regia_platform",
            "--no-default-features",
            "--lib",
        ],
        "regia_platform does not compile without its window feature (a headless hub or server)",
    ),
    (
        &[
            "check",
            "--locked",
            "-p",
            "regia_net",
            "--no-default-features",
            "--features",
            "ecs",
            "--lib",
        ],
        "regia_net with only the ecs feature does not compile (it links regia_platform without window)",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Each headless crate is checked alone with its default features off, so a window-only item
    /// that loses its `has_window` cfg fails here and not in a downstream server.
    #[test]
    fn regia_platform_and_regia_net_are_built_alone_without_default_features() {
        for krate in ["regia_platform", "regia_net", "dedicated_server"] {
            let (args, what) = COMMANDS
                .iter()
                .find(|(a, _)| a.windows(2).any(|w| w == ["-p", krate]))
                .unwrap_or_else(|| panic!("no command builds {krate}: {COMMANDS:?}"));
            assert!(args.contains(&"--no-default-features"), "{what}: {args:?}");
            assert!(args.contains(&"--locked"), "{what}: {args:?}");
            assert_eq!(
                args.iter().filter(|a| **a == "-p").count(),
                1,
                "{what}: one package per run, so no other member's features unify in"
            );
            assert!(!args.contains(&"--workspace"), "{what}: {args:?}");
        }
        let platform = COMMANDS
            .iter()
            .find(|(a, _)| a.windows(2).any(|w| w == ["-p", "regia_platform"]))
            .map(|(a, _)| *a)
            .unwrap_or_default();
        assert!(
            !platform.contains(&"--features"),
            "regia_platform must build with no feature at all: {platform:?}"
        );
        let net = COMMANDS
            .iter()
            .find(|(a, _)| a.windows(2).any(|w| w == ["-p", "regia_net"]))
            .map(|(a, _)| *a)
            .unwrap_or_default();
        assert!(
            net.windows(2).any(|w| w == ["--features", "ecs"]),
            "regia_net's ecs feature is the one that links regia_platform: {net:?}"
        );
    }

    /// The `ecs` feature is what links `regia_platform` with its default features off; if the
    /// manifest stops doing that, the regia_net row no longer covers the headless platform build.
    #[test]
    fn regia_net_links_regia_platform_without_its_default_features() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .join("crates/regia_net/Cargo.toml");
        let text = std::fs::read_to_string(&manifest).expect("regia_net manifest");
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with("regia_platform"))
            .expect("regia_platform dependency line");
        assert!(line.contains("default-features = false"), "{line}");
        assert!(
            text.contains("\"dep:regia_platform\""),
            "ecs links regia_platform"
        );
    }
}
