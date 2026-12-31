// SPDX-License-Identifier: MPL-2.0
//! The `regia` command as a library (`docs/specs/21-tooling-and-packaging.md` § 1).
//!
//! The binary in `src/main.rs` parses arguments and dispatches. Only [`new_project`] lives
//! here, with [`distribution`] (spec 94), [`session`] (the multi-process session harness),
//! [`dcc_feed`] (the reference client, which its conformance tests read), [`key_track`]
//! (the key-track format), [`play_install`] (a fresh-home install and a physical-key driver),
//! [`contact_sheet`] (labeled JPEG sheets, ADR-8036), [`test_fleet`] (`regia test fleet`) and
//! [`manifest`] (the project manifest and build profiles, ADR-10537, ADR-15746), and
//! [`walkthrough`] (the tutorial runner, which `cargo xtask walkthrough` shares).
//! The other commands stay in the binary.
//! The editor keeps its own copy of this scaffolding (`regia_editor::scaffold`): both crates are
//! the Tools layer, so neither may depend on the other.

// `println!` and its siblings write to the console of the command that runs (ADR-16920).
#[macro_use]
extern crate regia_project_upgrade;

pub mod contact_sheet;
pub use regia_project_upgrade::cli_reference;
pub use regia_project_upgrade::cli_reference::exit_code;
pub use regia_project_upgrade::console;
pub mod dcc_feed;
pub use regia_project_upgrade::distribution;
pub use regia_project_upgrade::key_track;
pub mod lobby_hub_args;
pub mod new_project;
pub mod play_install;
pub use regia_project_upgrade::session;

// Shipping package audit (ADR-8062).
pub mod package_hygiene;
// Windows Authenticode signing for `regia package --sign` (ADR-10416).
pub mod windows_sign;
// Whether a package links the media codecs: off by default, `media-codecs` opts in (FI-31, ADR-11474).
pub mod package_codecs;

// Physical input backend and bounded log-driven feedback (ADR-12145).
pub mod play_physical;
// The browser game package: `regia.web_package/1`, budgets, header recipes (spec 141 § 2, ADR-11454).
pub mod web_package;
// Shared project upgrade inspection and migrators (ADR-11497).
pub use regia_project_upgrade::upgrade_project;
// `regia test fleet --copies N` (spec 41 § 14.5, ADR-16414).
pub mod test_fleet;
// Steam depot upload attempt bound. `regia steam upload` passes `--retries` here.
pub mod steam_upload;
// The relay loop `regia-lobby-hub` and `regia-relay` share, and the relay's command line (ADR-16839).
pub mod relay_args;
pub mod relay_loop;

// Project manifest and build profiles (ADR-10537, ADR-15746).
pub mod manifest;
// The tutorial runner of `regia walkthrough` and `cargo xtask walkthrough` (ADR-16989).
pub mod walkthrough;
