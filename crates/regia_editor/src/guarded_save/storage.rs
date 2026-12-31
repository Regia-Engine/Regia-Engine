// SPDX-License-Identifier: MPL-2.0
//! Path validation, immutable payloads and save record publication.

use std::io;
use std::path::{Component, Path, PathBuf};

use regia_core::project_save_format::MAX_RECORD_BYTES;

use super::SaveError;

pub(super) const HEAD: &str = ".regia/guarded/manifest.project-save.ron";
pub(super) const OWNER: &str = ".regia/guarded/owner.project-lock.ron";
pub(super) const PENDING: &str = ".regia/guarded/pending.project-undo.ron";

fn has_guarded_dir(root: &Path, state: &str) -> Result<bool, SaveError> {
    let state = root.join(state);
    for dir in [&state, &state.join("guarded")] {
        match dir.symlink_metadata() {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(SaveError::io(format!("{} must be a directory", dir.display()))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(SaveError::io(err)),
        }
    }
    Ok(true)
}

fn uses_legacy_store(root: &Path) -> Result<bool, SaveError> {
    use regia_core::brand::{LEGACY_PROJECT_STATE_DIR, PROJECT_STATE_DIR, project_state_dir};
    if has_guarded_dir(root, LEGACY_PROJECT_STATE_DIR)? {
        if LEGACY_PROJECT_STATE_DIR != PROJECT_STATE_DIR && has_guarded_dir(root, PROJECT_STATE_DIR)? {
            return Err(SaveError::io(
                "both state directories contain a guarded project history",
            ));
        }
        return Ok(true);
    }
    Ok(project_state_dir(root).ends_with(LEGACY_PROJECT_STATE_DIR))
}

pub(super) fn has_state(root: &Path) -> Result<bool, SaveError> {
    use regia_core::brand::{LEGACY_PROJECT_STATE_DIR, PROJECT_STATE_DIR};
    let state = if uses_legacy_store(root)? {
        LEGACY_PROJECT_STATE_DIR
    } else {
        PROJECT_STATE_DIR
    };
    has_guarded_dir(root, state)
}

/// A journal key always means the literal project file. Reject even internal aliases so two
/// spellings cannot undo the same file twice or redirect a content write to the save metadata.
pub(super) fn path(root: &Path, key: &str) -> Result<PathBuf, SaveError> {
    let legacy_key;
    let key = if (key == ".regia/guarded" || key.starts_with(".regia/guarded/")) && uses_legacy_store(root)? {
        legacy_key = key.replacen(".regia", regia_core::brand::LEGACY_PROJECT_STATE_DIR, 1);
        &legacy_key
    } else {
        key
    };
    let clean = regia_core::project_path::check_relative(key).map_err(SaveError::io)?;
    let mut current = root.to_owned();
    for part in clean.components() {
        let Component::Normal(part) = part else {
            return Err(SaveError::io("invalid path component"));
        };
        current.push(part);
        match current.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {
                return Err(SaveError::io(format!("{} is a symlink", current.display())));
            }
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(SaveError::io(err)),
            _ => {}
        }
    }
    Ok(current)
}

pub(super) fn read(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, SaveError> {
    match regia_core::project_path::read_regular_capped(path, limit) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(SaveError::io(format!("cannot read {}: {err}", path.display()))),
    }
}

pub(super) fn record(root: &Path, key: &str) -> Result<Option<Vec<u8>>, SaveError> {
    read(&path(root, key)?, MAX_RECORD_BYTES as u64)
}

pub(super) fn encode<T: serde::Serialize>(data: &T) -> Result<Vec<u8>, SaveError> {
    let bytes = ron::ser::to_string(data).map_err(SaveError::io)?.into_bytes();
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(SaveError::io("save metadata exceeds its size limit"));
    }
    Ok(bytes)
}

pub(super) fn replace(path: &Path, value: Option<&[u8]>) -> Result<(), SaveError> {
    replace_bytes(path, value).map_err(SaveError::io)
}

pub(super) fn replace_bytes(path: &Path, value: Option<&[u8]>) -> Result<(), String> {
    match value {
        Some(bytes) => crate::atomic_write::install(path, bytes, false),
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other.map_err(|err| err.to_string()),
        },
    }
}

pub(super) fn immutable(path: &Path, bytes: &[u8]) -> Result<(), SaveError> {
    if let Some(old) = read(path, bytes.len() as u64)? {
        if old == bytes {
            return Ok(());
        }
        return Err(SaveError::io(format!(
            "immutable contents differ at {}",
            path.display()
        )));
    }
    crate::atomic_write::install(path, bytes, true).map_err(SaveError::io)
}

pub(super) fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn object(root: &Path, hash: &str) -> Result<PathBuf, SaveError> {
    path(root, &format!(".regia/guarded/objects/{hash}"))
}

pub(super) fn store(root: &Path, bytes: &[u8]) -> Result<String, SaveError> {
    let hash = digest(bytes);
    immutable(&object(root, &hash)?, bytes)?;
    Ok(hash)
}

pub(super) fn load(root: &Path, hash: &str) -> Result<Vec<u8>, SaveError> {
    let bytes =
        read(&object(root, hash)?, u64::MAX)?.ok_or_else(|| SaveError::io("missing checkpoint object"))?;
    if digest(&bytes) != hash {
        return Err(SaveError::io("checkpoint object digest mismatch"));
    }
    Ok(bytes)
}

pub(super) fn checkpoint_path(root: &Path, revision: u64) -> Result<PathBuf, SaveError> {
    path(
        root,
        &format!(".regia/guarded/checkpoints/{revision:020}.project-save.ron"),
    )
}

pub(super) fn checkpoint(root: &Path, revision: u64, bytes: &[u8]) -> Result<(), SaveError> {
    immutable(&checkpoint_path(root, revision)?, bytes)
}
