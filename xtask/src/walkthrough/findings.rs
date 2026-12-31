// SPDX-License-Identifier: MPL-2.0
//! What the reading pass over the pages found, and what is open for the owner.

use serde::Serialize;

/// One problem the reading pass found in a page, and what was done about it.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Finding {
    /// Page under `book/` (or the engine part).
    pub page: &'static str,
    /// What would stop or mislead an outside reader.
    pub problem: &'static str,
    /// The fix.
    pub fix: &'static str,
}

/// The reading pass's log (ADR-2954): every instruction that failed, was missing or assumed repo
/// knowledge, with its fix. Kept here so `report.json` carries it.
pub const FINDINGS: &[Finding] = &[
    Finding {
        page: "start/install.md",
        problem: "Says the engine is a checkout but never says how the reader gets it or what to do with the \
                  release archive `regia engine package` makes.",
        fix: "New section 0: unpack `regia-engine-<version>.tar.gz` where it will stay and work inside it.",
    },
    Finding {
        page: "start/install.md",
        problem: "No Linux system packages listed; the build stops at `alsa-sys`/`libudev-sys` without \
                  pkg-config and the -dev packages CI installs.",
        fix: "Lists the Debian/Ubuntu, Fedora and Arch package names (the set ci.yml installs), plus xvfb and \
              Mesa for headless runs.",
    },
    Finding {
        page: "start/install.md",
        problem: "`export PATH=\"$PWD/target/release:$PATH\"` only lasts for that terminal, and is wrong when \
                  CARGO_TARGET_DIR is set.",
        fix: "Says to put the line, with the absolute path, in the shell profile, and where the programs are \
              when CARGO_TARGET_DIR is set.",
    },
    Finding {
        page: "start/install.md",
        problem: "The install steps are `sh` only; a Windows reader has no `PATH` command and no unpack step.",
        fix: "A PowerShell block (tar, build, `$env:Path`) and where to make the path permanent.",
    },
    Finding {
        page: "start/install.md",
        problem: "Nothing checks that the unpacked engine is complete.",
        fix: "Adds `regia engine verify .` after the build.",
    },
    Finding {
        page: "start/install.md",
        problem: "`console` fences with `$ ` prompts cannot be pasted into a shell.",
        fix: "The walkthrough's commands are `sh` fences without prompts.",
    },
    Finding {
        page: "start/install.md",
        problem: "Section 4 runs plain `regia doctor`, which always checks the Android tools; with Android \
                  \"optional\" (section 5) a desktop-only reader gets `jdk_missing` and `gradle_missing` and a \
                  failed doctor (seen on buildhost).",
        fix: "Section 4 runs `regia doctor --platform linux` (or `windows`); plain `regia doctor` after the Android \
              setup. The default section list is in doctor.rs (listed for the lead).",
    },
    Finding {
        page: "getting-started.md",
        problem: "Does not say where to run `regia new`; run inside the engine folder, the project lands inside \
                  the engine release.",
        fix: "Says to run it from the folder that holds your projects (the walkthrough runs it from `~`).",
    },
    Finding {
        page: "getting-started.md",
        problem: "The template table lists `net-game` but `first_person` and `top_down` have no command anywhere \
                  in the book.",
        fix: "Example commands for `first_person` and `top_down` under the table.",
    },
    Finding {
        page: "getting-started.md",
        problem: "Step 3 tells the reader to add `regia = { path = \"../../regia/crates/regia\" }` lines: a \
                  path that only exists in the engine team's layout.",
        fix: "Says to copy the path prefix from the `regia` line `regia new` wrote.",
    },
    Finding {
        page: "start/running.md",
        problem: "`--exit-after-frames` is documented for the samples only; a generated game ignored it and ran \
                  forever, so `templates-check`'s 5-frame smoke and any scripted check of a new project could \
                  not end.",
        fix: "Every template's launcher (and the quick and net game mains) handles `--exit-after-frames N` and \
              returns the app's exit code; running.md documents it for projects.",
    },
    Finding {
        page: "start/running.md",
        problem: "No command to check the Android crate without a device, and `regia upgrade-project` (to run \
                  after every engine update, spec 94) is not mentioned in the getting-started pages.",
        fix: "Adds `cargo ndk -t arm64-v8a check -p my_game_android` and an \"After an engine update\" section.",
    },
    Finding {
        page: "user-guide/quick-start.md",
        problem: "`regia run` and `regia package` need `launcher/`; the quick template has none and the page did \
                  not say which commands apply.",
        fix: "Says `cargo run` runs it, `regia package` packages the root crate, and `regia run` is for \
              workspace templates.",
    },
    Finding {
        page: "tutorials/third-person.md",
        problem: "`regia package --profile shipping` needs cargo-zigbuild and zig (the glibc 2.31 floor) and \
                  install.md never mentions them.",
        fix: "Names the requirement and `--glibc host` next to the command.",
    },
    Finding {
        page: "tutorials/arena.md",
        problem: "Every command (`cargo run -p arena`, `--project samples/arena`, `cargo xtask soak`) needs the \
                  engine repository's workspace; a game developer with a release has `samples/` but the page does not \
                  say to run from the engine folder.",
        fix: "Says the page runs from the engine folder (the release includes the samples).",
    },
    Finding {
        page: "tutorials/networked-game.md",
        problem: "Uses `--template net-game` while `regia_templates::TEMPLATE_IDS` says `net_game` (both are \
                  accepted), and has no command that runs without a second terminal.",
        fix: "Says `regia package` does not package the net-game layout yet (seen in the run; package.rs, for \
              the lead), gives the release build of the client as the stand-in (the walkthrough's net_game \
              package stage) and adds the one-process check \
              `cargo run -p tag_yard_client -- --headless --host --bot --ticks 120`.",
    },
];

/// Project questions the walkthrough surfaces (not decided here).
pub const OWNER_QUESTIONS: &[&str] = &[
    "docs/versions.md's v1.0 row says a game developer reaches a packaged build \"without engine source\", while \
     book/start/install.md says the engine is distributed as source and projects path-depend on the checkout. \
     The delivery channel is open project question Q15; the walkthrough rehearses what the book says today (a \
     source release archive).",
];
