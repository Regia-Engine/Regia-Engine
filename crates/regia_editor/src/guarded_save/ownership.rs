// SPDX-License-Identifier: MPL-2.0
//! A stable lease inode and a separately replaceable, human-readable owner record.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use regia_core::project_save_format::{Holder, VERSION};

use super::{SaveError, storage};

#[derive(Debug)]
pub(super) struct Ownership {
    pub holder: Holder,
    pub stale: Option<Holder>,
    lease: Option<File>,
    root: PathBuf,
}

fn identity() -> Holder {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".into());
    let host = regia_platform::local_host_name().unwrap_or_else(|| "unknown".into());
    Holder {
        format_version: VERSION,
        user,
        host,
        pid: std::process::id(),
    }
}

fn holder(root: &Path) -> Result<Option<Holder>, SaveError> {
    storage::record(root, storage::OWNER)?
        .map(|bytes| Holder::parse(&bytes).map_err(SaveError::io))
        .transpose()
}

fn definitely_dead(old: &Holder, me: &Holder) -> bool {
    old.host != "unknown"
        && old.host == me.host
        && regia_platform::local_process_alive(old.pid) == Some(false)
}

/// Whether `old` holds the project without a look at its lease. On this computer the lease decides: a process number
/// is used again after a restart, and a crashed editor's number may belong to another program by now.
fn holds(old: &Holder, me: &Holder) -> bool {
    let here = old.host == me.host && old.host != "unknown";
    !here && !definitely_dead(old, me)
}

fn stable_file(root: &Path, key: &str) -> Result<File, SaveError> {
    let path = storage::path(root, key)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| SaveError::io(format!("cannot open {}: {e}", path.display())))
}

impl Ownership {
    pub fn open(root: &Path) -> Result<Self, SaveError> {
        let me = identity();
        let reader = |holder| Self {
            holder,
            stale: None,
            lease: None,
            root: root.to_owned(),
        };
        if let Some(old) = holder(root)?
            && holds(&old, &me)
        {
            return Ok(reader(old));
        }
        let dir = storage::path(root, ".regia/guarded")?;
        std::fs::create_dir_all(dir).map_err(SaveError::io)?;
        // This short lock serializes publication on simultaneous first opens. The writer
        // holds the separate lease until its owner record has been removed on close.
        let entry = stable_file(root, ".regia/guarded/open.lease")?;
        entry.lock().map_err(SaveError::io)?;
        let previous = holder(root)?;
        if let Some(old) = &previous
            && holds(old, &me)
        {
            return Ok(reader(old.clone()));
        }
        let lease = stable_file(root, ".regia/guarded/writer.lease")?;
        match lease.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                // A PID can be invisible in this process namespace while its OS lease is still live.
                return previous.map(reader).ok_or_else(|| {
                    SaveError::io(
                        "project writer holds its lease without an owner record; reopen the project",
                    )
                });
            }
            Err(TryLockError::Error(err)) => return Err(SaveError::io(err)),
        }
        let bytes = storage::encode(&me)?;
        Holder::parse(&bytes).map_err(SaveError::io)?;
        storage::replace(&storage::path(root, storage::OWNER)?, Some(&bytes))?;
        Ok(Self {
            holder: me,
            stale: previous,
            lease: Some(lease),
            root: root.to_owned(),
        })
    }

    pub fn read_only(&self) -> bool {
        self.lease.is_none()
    }

    pub fn check(&self) -> Result<(), SaveError> {
        if self.read_only() {
            return Err(SaveError::ReadOnly(self.holder.clone()));
        }
        match holder(&self.root)? {
            Some(owner) if owner == self.holder => Ok(()),
            Some(owner) => Err(SaveError::ReadOnly(owner)),
            None => Err(SaveError::io(
                "project writer ownership was removed; reopen the project",
            )),
        }
    }
}

impl Drop for Ownership {
    fn drop(&mut self) {
        if self.lease.is_none() {
            return;
        }
        let Ok(entry) = stable_file(&self.root, ".regia/guarded/open.lease") else {
            return;
        };
        if entry.lock().is_err() {
            return;
        }
        if holder(&self.root).ok().flatten().as_ref() == Some(&self.holder)
            && let Ok(path) = storage::path(&self.root, storage::OWNER)
        {
            let _ = std::fs::remove_file(path);
        }
        drop(self.lease.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_of_this_computer_without_a_lease_is_stale() {
        let root = regia_test_utils::temp::unique_temp_dir("owner-lease");
        // A crashed editor whose process number now belongs to a live process: this one.
        let left = Ownership::open(&root).expect("open").holder.clone();
        let bytes = storage::encode(&left).expect("record");
        storage::replace(&storage::path(&root, storage::OWNER).expect("path"), Some(&bytes)).expect("write");
        let first = Ownership::open(&root).expect("open");
        assert!(!first.read_only());
        assert_eq!(first.stale, Some(left));
        let second = Ownership::open(&root).expect("open");
        assert!(second.read_only(), "the first one holds the lease");
        drop((first, second));
        std::fs::remove_dir_all(&root).expect("clean up");
    }
}
