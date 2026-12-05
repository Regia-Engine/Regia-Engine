// SPDX-License-Identifier: MPL-2.0
//! Checked downloads for `regia setup` (spec 125 § 6.3): `curl` through the one spawner into
//! `<dest>.part`, resumed when the server supports ranges, checked against the published hash,
//! renamed into place; a file that fails its check is deleted (`download_hash_mismatch`).

use std::path::{Path, PathBuf};

use super::SetupError;
use super::host::{CommandSpec, Host};

/// The hash a download must have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Regia's own archives: BLAKE3 from the release hash list, and the size.
    Blake3 {
        /// Lowercase hex.
        hash: String,
        /// Bytes.
        size: u64,
    },
    /// Third-party files with a published SHA-256 (`rustup-init`), lowercase hex.
    Sha256(String),
}

fn part_path(dest: &Path) -> PathBuf {
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    PathBuf::from(part)
}

fn failed(url: &str, detail: &str) -> SetupError {
    SetupError::new(
        "download_failed",
        format!("cannot download {url}: {detail}"),
        "check the network connection and run the step again (a partial download resumes)",
    )
}

/// Downloads `url` to `dest` with no hash (a hash list itself).
///
/// # Errors
///
/// `download_failed`.
pub fn fetch(host: &dyn Host, url: &str, dest: &Path) -> Result<(), SetupError> {
    let part = part_path(dest);
    curl(host, url, &part)?;
    std::fs::rename(&part, dest).map_err(|err| failed(url, &err.to_string()))
}

fn curl(host: &dyn Host, url: &str, part: &Path) -> Result<(), SetupError> {
    if let Some(parent) = part.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| failed(url, &format!("{}: {err}", parent.display())))?;
    }
    let args: Vec<String> = vec![
        "-fsSL".into(),
        "--retry".into(),
        "2".into(),
        "-C".into(),
        "-".into(),
        url.into(),
        "-o".into(),
        part.display().to_string(),
    ];
    let out = host.spawn(&CommandSpec::action("curl", &args))?;
    if !out.success {
        let _ = std::fs::remove_file(part);
        return Err(failed(url, "curl failed"));
    }
    Ok(())
}

/// Whether the file at `path` has the expected hash (and size).
pub fn matches(path: &Path, expect: &Expect) -> bool {
    match expect {
        Expect::Blake3 { hash, size } => {
            std::fs::metadata(path).is_ok_and(|m| m.len() == *size)
                && std::fs::read(path).is_ok_and(|b| blake3::hash(&b).to_hex().as_str() == hash.as_str())
        }
        Expect::Sha256(hash) => regia_pt::sha256_file_hex(path).is_ok_and(|h| h.eq_ignore_ascii_case(hash)),
    }
}

/// Downloads `url` to `dest` and checks it. A file already at `dest` with the right hash is kept
/// (no download). A download that fails its check is deleted.
///
/// # Errors
///
/// `download_failed` or `download_hash_mismatch`.
pub fn fetch_checked(host: &dyn Host, url: &str, dest: &Path, expect: &Expect) -> Result<(), SetupError> {
    if matches(dest, expect) {
        return Ok(());
    }
    let part = part_path(dest);
    curl(host, url, &part)?;
    if !matches(&part, expect) {
        let _ = std::fs::remove_file(&part);
        return Err(SetupError::new(
            "download_hash_mismatch",
            format!("{url} does not match its published hash; the download was deleted"),
            "run the step again; if it fails again, the file on the server is not the published one: report it",
        ));
    }
    std::fs::rename(&part, dest).map_err(|err| failed(url, &err.to_string()))
}
