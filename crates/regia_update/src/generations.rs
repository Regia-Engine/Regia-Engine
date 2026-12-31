// SPDX-License-Identifier: MPL-2.0
//! Whole releases installed side by side, with one pointer to the current one (ADR-16852).
//!
//! A generation is one unpacked release archive in a folder named after the archive's SHA-256. A new generation is
//! unpacked, checked and flushed to disk beside the old one; only then does the pointer file change, with one
//! rename. Whatever stops the program before that rename, the old generation is untouched and still current;
//! after it, the new one is complete. No file of an installed generation is ever written over.
//!
//! ```text
//! <root>/current.json                  the pointer: the current generation and the one before it
//! <root>/generations/<sha256>/         one complete release
//! <root>/generations/<sha256>.staged/  a release being unpacked; cleared by the next install
//! <root>/download.part                 the private copy of the archive that is hashed and unpacked
//! <root>/lock                          held during an install or a rollback
//! ```
//!
//! The current and the previous generation are kept; older ones are removed after a switch. Whoever starts the
//! programs asks [`Generations::current`] and [`Generations::dir`] for the folder; nothing here starts one.
//!
//! [`crate::replace`] is the other way to update: it swaps single files inside one folder. Use that for an install
//! the user unpacked by hand, and generations for a folder a launcher owns.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use crate::manifest::ArchiveKind;
use crate::{archive, digest, hex, platform, published, replace, sums};

const POINTER: &str = "current.json";
const FOLDER: &str = "generations";
const LOCK: &str = "lock";
const DOWNLOAD: &str = "download.part";
const STAGED: &str = ".staged";
/// The scratch suffix [`archive::unpack`] adds to its destination.
const UNPACKING: &str = ".staged.unpacking";

/// Why an install, a rollback or a read was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationError {
    code: &'static str,
    detail: String,
}

impl GenerationError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    fn io(what: &str, path: &Path, err: &io::Error) -> Self {
        Self::new("io", format!("cannot {what} {}: {err}", path.display()))
    }

    /// The stable, lowercase machine code: `bad_name`, `name_not_digest`, `hash_mismatch`, `unpack_failed`,
    /// `program_missing`, `busy`, `bad_pointer`, `no_previous`, `generation_missing` or `io`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// What went wrong, for logs and `--json` output.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for GenerationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for GenerationError {}

/// One installed release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
    /// The archive's SHA-256 in lowercase hex; also the folder name.
    pub id: String,
    /// The archive's readable name.
    pub name: String,
}

/// What [`Generations::install`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    /// The generation that is current now.
    pub generation: Generation,
    /// The generation kept for [`Generations::roll_back`].
    pub previous: Option<Generation>,
    /// `false` when this release was current already.
    pub changed: bool,
    /// Archive size in bytes.
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pointer {
    current: Generation,
    previous: Option<Generation>,
}

/// The points at which a test stops an install, as a crash there would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The archive is copied and its hash checked.
    Copied,
    /// The new generation is unpacked in its staging folder.
    Unpacked,
    /// The new generation has its final name; the pointer still names the old one.
    Placed,
}

/// The generations below one folder.
#[derive(Clone, Debug)]
pub struct Generations {
    root: PathBuf,
    #[cfg(test)]
    stop: Option<Stage>,
}

impl Generations {
    /// Generations below `root`. Nothing is read or created until the first call.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            #[cfg(test)]
            stop: None,
        }
    }

    /// The folder of the generation `id`.
    #[must_use]
    pub fn dir(&self, id: &str) -> PathBuf {
        self.root.join(FOLDER).join(id)
    }

    /// The current generation, or `None` before the first install.
    ///
    /// # Errors
    /// `bad_pointer` when the pointer file is damaged (never reported as "nothing installed") and `io`.
    pub fn current(&self) -> Result<Option<Generation>, GenerationError> {
        Ok(self.pointer()?.map(|pointer| pointer.current))
    }

    /// The generation a rollback would return to.
    ///
    /// # Errors
    /// As [`Generations::current`].
    pub fn previous(&self) -> Result<Option<Generation>, GenerationError> {
        Ok(self.pointer()?.and_then(|pointer| pointer.previous))
    }

    /// Installs `archive` as a generation and makes it current.
    ///
    /// `sha256` is the digest from a verified signed list and `name` the archive's name in it. The archive is copied
    /// below the root first, and the copy is what is hashed and unpacked. `required` lists the programs, relative
    /// to the release's top folder, without which the release is refused; they are marked executable. A kept
    /// generation that still has them is reused without unpacking, so installing the previous release again only
    /// switches the pointer.
    ///
    /// # Errors
    /// Any [`GenerationError::code`] but `no_previous` and `generation_missing`. The current generation is unchanged
    /// after every error.
    pub fn install(
        &self,
        kind: ArchiveKind,
        archive: &Path,
        name: &str,
        sha256: &[u8; 32],
        required: &[&str],
    ) -> Result<Installed, GenerationError> {
        if !sums::safe_name(name) {
            return Err(GenerationError::new(
                "bad_name",
                format!("{name:?} is not a plain file name"),
            ));
        }
        if published::named_digest(name).is_some_and(|claimed| claimed != *sha256) {
            return Err(GenerationError::new(
                "name_not_digest",
                format!("{name} is named after another SHA-256 than the signed one"),
            ));
        }
        let folder = self.root.join(FOLDER);
        fs::create_dir_all(&folder).map_err(|err| GenerationError::io("create", &folder, &err))?;
        let _lock = self.lock()?;
        let before = self.pointer()?;

        let part = self.root.join(DOWNLOAD);
        let size = copy_checked(archive, &part, name, sha256).inspect_err(|_| {
            let _ = fs::remove_file(&part);
        })?;
        self.reached(Stage::Copied)?;

        let id = hex::encode(sha256);
        let kept = before.as_ref().is_some_and(|pointer| {
            pointer.current.id == id || pointer.previous.as_ref().is_some_and(|old| old.id == id)
        });
        let dir = self.dir(&id);
        if !(kept && required.iter().all(|program| dir.join(program).is_file())) {
            self.place(kind, &part, &id, required)?;
        }
        let _ = fs::remove_file(&part);
        self.reached(Stage::Placed)?;

        let generation = Generation {
            id,
            name: name.to_owned(),
        };
        let (changed, previous) = match before {
            Some(pointer) if pointer.current.id == generation.id => (false, pointer.previous),
            Some(pointer) => (true, Some(pointer.current)),
            None => (true, None),
        };
        let pointer = Pointer {
            current: generation.clone(),
            previous: previous.clone(),
        };
        if changed {
            self.write_pointer(&pointer)?;
        }
        self.prune(&pointer);
        Ok(Installed {
            generation,
            previous,
            changed,
            size,
        })
    }

    /// Makes the previous generation current again and returns it. The one it replaces becomes the previous one, so a
    /// second rollback goes forward again.
    ///
    /// # Errors
    /// `no_previous`, `generation_missing` when the previous folder is gone, `busy`, `bad_pointer` and `io`.
    pub fn roll_back(&self) -> Result<Generation, GenerationError> {
        let nothing = || GenerationError::new("no_previous", "no previous release is kept here");
        if !self.root.is_dir() {
            return Err(nothing());
        }
        let _lock = self.lock()?;
        let pointer = self.pointer()?.ok_or_else(nothing)?;
        let target = pointer.previous.ok_or_else(nothing)?;
        if !self.dir(&target.id).is_dir() {
            return Err(GenerationError::new(
                "generation_missing",
                format!(
                    "the folder of {} is gone; install that release again",
                    target.name
                ),
            ));
        }
        self.write_pointer(&Pointer {
            current: target.clone(),
            previous: Some(pointer.current),
        })?;
        Ok(target)
    }

    /// Unpacks the checked archive beside the other generations and gives it its final name.
    fn place(
        &self,
        kind: ArchiveKind,
        part: &Path,
        id: &str,
        required: &[&str],
    ) -> Result<(), GenerationError> {
        let dir = self.dir(id);
        let staged = self.dir(&format!("{id}{STAGED}"));
        // Left over from an install that was stopped, or a kept generation that lost a program. The pointer never
        // names a complete folder that is removed here.
        for old in [&dir, &staged, &self.dir(&format!("{id}{UNPACKING}"))] {
            remove_dir(old)?;
        }
        archive::unpack(kind, part, &staged).map_err(|err| {
            let _ = fs::remove_file(part);
            GenerationError::new("unpack_failed", err.to_string())
        })?;
        self.reached(Stage::Unpacked)?;
        let finished = finish(&staged, required).and_then(|()| {
            fs::rename(&staged, &dir).map_err(|err| GenerationError::io("move into place", &dir, &err))
        });
        if finished.is_err() {
            let _ = fs::remove_dir_all(&staged);
            let _ = fs::remove_file(part);
        }
        finished?;
        platform::sync_dir(&self.root.join(FOLDER));
        Ok(())
    }

    /// Removes every generation the pointer does not name. Best effort: a folder in use (Windows) stays until the
    /// next install.
    fn prune(&self, pointer: &Pointer) {
        let Ok(entries) = fs::read_dir(self.root.join(FOLDER)) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let kept = name == pointer.current.id.as_str()
                || pointer
                    .previous
                    .as_ref()
                    .is_some_and(|old| name == old.id.as_str());
            // Only names this module makes: anything else in the folder is not ours to remove.
            let ours = name
                .to_str()
                .is_some_and(|name| is_id(name.trim_end_matches(UNPACKING).trim_end_matches(STAGED)));
            if ours && !kept {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Holds the lock file until the returned handle is dropped; the system releases it when the process ends.
    fn lock(&self) -> Result<File, GenerationError> {
        let path = self.root.join(LOCK);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|err| GenerationError::io("open", &path, &err))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(GenerationError::new(
                "busy",
                "another update is running in this folder; try again when it has finished",
            )),
            // A file system without locks (some network shares) still gets the atomic pointer.
            Err(TryLockError::Error(err)) if err.kind() == io::ErrorKind::Unsupported => Ok(file),
            Err(TryLockError::Error(err)) => Err(GenerationError::io("lock", &path, &err)),
        }
    }

    fn pointer(&self) -> Result<Option<Pointer>, GenerationError> {
        let path = self.root.join(POINTER);
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(GenerationError::io("read", &path, &err)),
        }
        replace::read_state(&path)
            .and_then(|text| parse_pointer(&text))
            .map(Some)
            .ok_or_else(|| {
                GenerationError::new(
                    "bad_pointer",
                    format!(
                        "{} is damaged; the releases beside it are untouched",
                        path.display()
                    ),
                )
            })
    }

    fn write_pointer(&self, pointer: &Pointer) -> Result<(), GenerationError> {
        let entry =
            |generation: &Generation| serde_json::json!({"id": generation.id, "name": generation.name});
        let value = serde_json::json!({
            "format": 1,
            "current": entry(&pointer.current),
            "previous": pointer.previous.as_ref().map(entry),
        });
        let path = self.root.join(POINTER);
        replace::write_atomic(&path, format!("{value:#}\n").as_bytes())
            .map_err(|err| GenerationError::io("write", &path, &err))
    }

    /// Ends an install at `stage` when a test asks for it, leaving everything as a crash there would.
    fn reached(&self, stage: Stage) -> Result<(), GenerationError> {
        #[cfg(test)]
        if self.stop == Some(stage) {
            return Err(GenerationError::new("stopped", format!("{stage:?}")));
        }
        #[cfg(not(test))]
        let _ = stage;
        Ok(())
    }
}

/// Copies `archive` to `part` and checks the copy against `sha256`. Returns its size.
fn copy_checked(archive: &Path, part: &Path, name: &str, sha256: &[u8; 32]) -> Result<u64, GenerationError> {
    fs::copy(archive, part).map_err(|err| GenerationError::io("copy", archive, &err))?;
    let (actual, size) = File::open(part)
        .and_then(digest::sha256_reader)
        .map_err(|err| GenerationError::io("read", part, &err))?;
    if actual == *sha256 {
        Ok(size)
    } else {
        Err(GenerationError::new(
            "hash_mismatch",
            format!(
                "{name} has SHA-256 {}, the signed one is {}",
                hex::encode(&actual),
                hex::encode(sha256)
            ),
        ))
    }
}

/// Checks the required programs of an unpacked release, marks them executable and flushes the whole tree to disk.
fn finish(staged: &Path, required: &[&str]) -> Result<(), GenerationError> {
    for program in required {
        let path = staged.join(program);
        if !path.is_file() {
            return Err(GenerationError::new(
                "program_missing",
                format!("the release holds no {program}"),
            ));
        }
        platform::set_exec(&path, true).map_err(|err| GenerationError::io("mark executable", &path, &err))?;
    }
    sync_tree(staged).map_err(|err| GenerationError::io("flush", staged, &err))
}

/// Flushes every file and folder below `dir`, so the pointer can never name a release whose data is not on disk.
fn sync_tree(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        } else {
            // Windows flushes only through a handle opened for writing.
            OpenOptions::new().write(true).open(entry.path())?.sync_all()?;
        }
    }
    platform::sync_dir(dir);
    Ok(())
}

fn remove_dir(path: &Path) -> Result<(), GenerationError> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(GenerationError::io("clear", path, &err)),
    }
}

/// 64 lowercase hex digits. The id becomes a path, so nothing else from the pointer file is accepted.
fn is_id(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_pointer(text: &str) -> Option<Pointer> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    (value.get("format")?.as_u64()? == 1).then_some(())?;
    let entry = |value: &serde_json::Value| {
        let generation = Generation {
            id: value.get("id")?.as_str()?.to_owned(),
            name: value.get("name")?.as_str()?.to_owned(),
        };
        (is_id(&generation.id) && sums::safe_name(&generation.name)).then_some(generation)
    };
    let current = entry(value.get("current")?)?;
    let previous = match value.get("previous")? {
        serde_json::Value::Null => None,
        old => Some(entry(old)?),
    };
    Some(Pointer { current, previous })
}

#[cfg(test)]
mod tests;
