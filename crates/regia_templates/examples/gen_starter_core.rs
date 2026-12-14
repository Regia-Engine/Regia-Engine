// SPDX-License-Identifier: MPL-2.0
//! Regenerates the engine's `core` starter pack (`docs/specs/61` § 4.1) into
//! `starter-content/core/` at the repo root, or into the folder given as the first argument.
//! `cargo test -p regia_templates --test starter_pack core_pack_regenerates_bit_identically`
//! fails until the checked-in pack matches the generators.

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let out = std::env::args_os().nth(1).map_or_else(
        || {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../starter-content")
                .join(regia_templates::starter::CORE_PACK_ID)
        },
        PathBuf::from,
    );
    if out.exists()
        && let Err(e) = std::fs::remove_dir_all(&out)
    {
        eprintln!("cannot clear {}: {e}", out.display());
        return ExitCode::FAILURE;
    }
    match regia_templates::starter::build_core_pack(&out) {
        Ok(summary) => {
            println!(
                "wrote {} assets, {} files, {} bytes to {}",
                summary.assets,
                summary.files,
                summary.bytes,
                out.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{} ({})", e, e.code());
            ExitCode::FAILURE
        }
    }
}
