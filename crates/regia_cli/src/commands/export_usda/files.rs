// SPDX-License-Identifier: MPL-2.0
//! Puts the stage and its texture files in place together: all of them, or none.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::UsdaError;

/// One finished file.
pub(super) struct OutFile {
    pub(super) path: PathBuf,
    pub(super) bytes: Vec<u8>,
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Writes `textures`, then `stage`. After an error every destination holds what it held before.
///
/// All bytes reach the disk under temporary names first, so a full disk is found before any
/// destination changes. The stage comes last: a reader never sees a stage without its textures.
pub(super) fn commit(textures: &[OutFile], stage: &OutFile) -> Result<(), UsdaError> {
    if let Some(parent) = stage
        .path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|err| failed("create", parent, &err))?;
    }
    let mut done = Done::default();
    let result = place_all(textures, stage, &mut done);
    done.finish(result.is_ok());
    result
}

/// What the run has put on the disk so far.
#[derive(Default)]
struct Done {
    temps: Vec<PathBuf>,
    placed: Vec<PathBuf>,
    /// The older file moved out of the way, as (its place, where it is now).
    backups: Vec<(PathBuf, PathBuf)>,
}

impl Done {
    /// Removes the temporary files. After a failure also takes back what was placed.
    fn finish(self, succeeded: bool) {
        if succeeded {
            for (_, backup) in &self.backups {
                let _ = std::fs::remove_file(backup);
            }
        } else {
            for path in &self.placed {
                let _ = std::fs::remove_file(path);
            }
            for (path, backup) in &self.backups {
                let _ = std::fs::rename(backup, path);
            }
        }
        // A temporary file that reached its place no longer has this name.
        for temp in &self.temps {
            let _ = std::fs::remove_file(temp);
        }
    }
}

fn place_all(textures: &[OutFile], stage: &OutFile, done: &mut Done) -> Result<(), UsdaError> {
    let mut ready = Vec::new();
    for file in textures {
        // An older export of the same image needs no write.
        if std::fs::read(&file.path).is_ok_and(|old| old == file.bytes) {
            continue;
        }
        ready.push((write_temp(file, done)?, &file.path));
    }
    let stage_temp = write_temp(stage, done)?;
    for (temp, path) in ready {
        if path.is_dir() {
            return Err(UsdaError::new(
                "usda_write",
                format!("cannot write {}: it is a directory", path.display()),
            ));
        }
        if path.symlink_metadata().is_ok() {
            let backup = temp_path(path)?;
            std::fs::rename(path, &backup).map_err(|err| failed("replace", path, &err))?;
            done.backups.push((path.clone(), backup));
        }
        std::fs::rename(&temp, path).map_err(|err| failed("write", path, &err))?;
        done.placed.push(path.clone());
    }
    std::fs::rename(&stage_temp, &stage.path).map_err(|err| failed("write", &stage.path, &err))
}

fn write_temp(file: &OutFile, done: &mut Done) -> Result<PathBuf, UsdaError> {
    let temp = temp_path(&file.path)?;
    done.temps.push(temp.clone());
    let write = || {
        let mut target = File::create(&temp)?;
        target.write_all(&file.bytes)?;
        target.sync_all()
    };
    write().map_err(|err| failed("write", &temp, &err))?;
    Ok(temp)
}

/// A name beside `path` that no other run uses.
fn temp_path(path: &Path) -> Result<PathBuf, UsdaError> {
    let Some(name) = path.file_name() else {
        return Err(UsdaError::new(
            "usda_write",
            format!("{} does not name a file", path.display()),
        ));
    };
    let mut name = name.to_os_string();
    let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}.{n}.tmp", std::process::id()));
    Ok(path.with_file_name(name))
}

fn failed(action: &str, path: &Path, err: &std::io::Error) -> UsdaError {
    UsdaError::new("usda_write", format!("cannot {action} {}: {err}", path.display()))
}
