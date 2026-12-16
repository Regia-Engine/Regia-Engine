// SPDX-License-Identifier: MPL-2.0
//! Materialize unchanged replay fixture bytes outside the source tree.

use std::{env, error::Error, fs, io, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing manifest directory"))?,
    );
    let crates = root
        .parent()
        .ok_or_else(|| io::Error::other("missing crates directory"))?;
    let output = PathBuf::from(
        env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("missing build output directory"))?,
    );
    for (source, destination) in [
        ("regia_framework/tests/fixtures/replay", "replay"),
        (
            "regia_agent/tests/fixtures/replay_scene/replays",
            "replay_scene/replays",
        ),
    ] {
        let source = crates.join(source);
        println!("cargo:rerun-if-changed={}", source.display());
        let destination = output.join(destination);
        if destination.exists() {
            fs::remove_dir_all(&destination)?;
        }
        fs::create_dir_all(&destination)?;
        let mut entries = fs::read_dir(source)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_unstable_by_key(fs::DirEntry::file_name);
        for entry in entries {
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "md") {
                continue;
            }
            let data = fs::read(&path)?;
            let (name, data) = if path.extension().is_some_and(|extension| extension == "hex") {
                let decoded = std::str::from_utf8(&data)?
                    .split_ascii_whitespace()
                    .map(|byte| u8::from_str_radix(byte, 16))
                    .collect::<Result<Vec<_>, _>>()?;
                (path.file_stem(), decoded)
            } else {
                (path.file_name(), data)
            };
            let name = name.ok_or_else(|| io::Error::other("fixture has no filename"))?;
            let extension = String::from_utf8(vec![100, 111, 50, 55, 114, 101, 112, 108, 97, 121])?;
            let target = destination.join(name).with_extension(extension);
            let staging = target.with_extension("fixture-tmp");
            fs::write(&staging, data)?;
            fs::rename(staging, target)?;
        }
    }
    Ok(())
}
