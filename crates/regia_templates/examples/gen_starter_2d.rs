// SPDX-License-Identifier: MPL-2.0
//! Regenerates the `core_2d` starter pack (`docs/specs/143` § 7.1) into
//! `starter-content/core_2d/` at the repo root and the template media files under
//! `crates/regia_templates/templates/`. With an argument, writes both under that folder instead.
//! `cargo test -p regia_templates --test starter_core_2d` fails until the checked-in files match
//! the generators.

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let (pack, templates) = match std::env::args_os().nth(1).map(PathBuf::from) {
        Some(root) => (root.join("core_2d"), root.join("templates")),
        None => (
            manifest
                .join("../../starter-content")
                .join(regia_templates::starter::CORE_2D_PACK_ID),
            manifest.join("templates"),
        ),
    };
    if pack.exists()
        && let Err(e) = std::fs::remove_dir_all(&pack)
    {
        eprintln!("cannot clear {}: {e}", pack.display());
        return ExitCode::FAILURE;
    }
    match regia_templates::starter::build_core_2d_pack(&pack) {
        Ok(summary) => println!(
            "wrote {} assets, {} files, {} bytes to {}",
            summary.assets,
            summary.files,
            summary.bytes,
            pack.display()
        ),
        Err(e) => {
            eprintln!("{} ({})", e, e.code());
            return ExitCode::FAILURE;
        }
    }
    match regia_templates::starter::build_template_assets(&templates) {
        Ok(written) => {
            println!(
                "wrote {} template files to {}",
                written.len(),
                templates.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{} ({})", e, e.code());
            ExitCode::FAILURE
        }
    }
}
