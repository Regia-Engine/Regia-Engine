// SPDX-License-Identifier: MPL-2.0
//! Project writer ownership, optimistic revision checks and immutable save checkpoints (ADR-15973).

mod ownership;
mod storage;
mod writes;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regia_agent::protocol::RpcError;
use regia_core::project_save_format::{Holder, Manifest, Pending, VERSION, check_key};
use regia_ecs::prelude::{Resource, World, bevy_ecs};
use serde_json::{Value, json};

pub(crate) use writes::{capture, collect, has_output_directory, remove_file, write_file};

/// A guarded-save refusal. Its code is stable across the UI and protocol.
#[derive(Debug)]
pub enum SaveError {
    /// Another editor owns the project.
    ReadOnly(Holder),
    /// The manifest has advanced since the session loaded it.
    Conflict {
        /// Session's loaded revision.
        loaded: u64,
        /// Revision currently on disk.
        disk: u64,
    },
    /// Filesystem, format, lost ownership or integrity failure.
    Io(String),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadOnly(h) => write!(
                f,
                "project_read_only: project held by {} on {} (PID {})",
                h.user, h.host, h.pid
            ),
            Self::Conflict { loaded, disk } => write!(
                f,
                "project_revision_conflict: loaded revision {loaded}, disk revision {disk}. Use Save As to keep a separate copy or reopen the project."
            ),
            Self::Io(message) => write!(f, "project_save_failed: {message}"),
        }
    }
}

impl std::error::Error for SaveError {}

impl From<SaveError> for String {
    fn from(err: SaveError) -> Self {
        err.to_string()
    }
}

impl SaveError {
    pub(super) fn io(e: impl fmt::Display) -> Self {
        Self::Io(e.to_string())
    }
    /// The machine-readable protocol code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::ReadOnly(_) => "project_read_only",
            Self::Conflict { .. } => "project_revision_conflict",
            Self::Io(_) => "project_save_failed",
        }
    }

    pub(crate) fn rpc(self) -> RpcError {
        let mut err = RpcError::invalid_params(self.to_string());
        let mut data = json!({"code":self.code(),"reason":self.code()});
        match self {
            Self::ReadOnly(holder) => data["holder"] = json!(holder),
            Self::Conflict { loaded, disk } => {
                data["loaded_revision"] = json!(loaded);
                data["disk_revision"] = json!(disk);
                data["hint"] = json!(
                    "Save As to a separate project with editor.save_project_as, or reopen to load the disk revision"
                );
                data["save_as_method"] = json!("editor.save_project_as");
            }
            Self::Io(_) => {}
        }
        err.data = Some(data);
        err
    }
}

#[derive(Debug)]
struct Session {
    root: PathBuf,
    owner: ownership::Ownership,
    revision: Mutex<u64>,
}

/// The project's session lease and its loaded revision. Clones share the same lease.
#[derive(Resource, Debug, Clone)]
pub struct ProjectSession(Arc<Session>);

fn head(root: &Path) -> Result<Manifest, SaveError> {
    match storage::record(root, storage::HEAD)? {
        Some(bytes) => Manifest::parse(&bytes).map_err(SaveError::io),
        None => Ok(Manifest {
            format_version: VERSION,
            revision: 0,
            files: BTreeMap::new(),
        }),
    }
}

/// Checks and rolls back an interrupted transaction or finishes the checkpoint of a committed one.
/// Content paths and object digests are validated before the first rollback write.
fn reconcile(root: &Path) -> Result<(), SaveError> {
    let Some(bytes) = storage::record(root, storage::PENDING)? else {
        return Ok(());
    };
    let pending = Pending::parse(&bytes).map_err(SaveError::io)?;
    let current = head(root)?;
    if current.revision == pending.revision {
        let candidate_bytes = storage::load(root, &pending.manifest_digest)?;
        let candidate = Manifest::parse(&candidate_bytes).map_err(SaveError::io)?;
        if Some(candidate.revision) != pending.revision.checked_add(1) {
            return Err(SaveError::io("pending save names a different revision"));
        }
        let mut restore = Vec::new();
        for (key, old) in pending.before {
            let path = storage::path(root, &key)?;
            let now = storage::read(&path, u64::MAX)?.as_deref().map(storage::digest);
            if now == old {
                continue;
            }
            if now.as_ref() != candidate.files.get(&key) {
                return Err(SaveError::io(format!(
                    "{} changed after the interruption. Preserve the external edits before retrying recovery.",
                    path.display()
                )));
            }
            if let Some(hash) = &old {
                storage::load(root, hash)?;
            }
            restore.push((path, old));
        }
        for (path, old) in restore {
            let bytes = old.map(|hash| storage::load(root, &hash)).transpose()?;
            storage::replace(&path, bytes.as_deref())?;
        }
    } else {
        let bytes =
            storage::record(root, storage::HEAD)?.ok_or_else(|| SaveError::io("missing commit manifest"))?;
        if Some(current.revision) != pending.revision.checked_add(1)
            || storage::digest(&bytes) != pending.manifest_digest
        {
            return Err(SaveError::Conflict {
                loaded: pending.revision,
                disk: current.revision,
            });
        }
        storage::checkpoint(root, current.revision, &bytes)?;
    }
    storage::replace(&storage::path(root, storage::PENDING)?, None)
}

impl ProjectSession {
    /// Opens a project for writing or inspection and recovers an interrupted writer on writable open.
    pub fn open(root: &Path) -> Result<Self, SaveError> {
        let root = root.canonicalize().map_err(SaveError::io)?;
        if !regia_core::brand::is_project_root(&root) {
            return Err(SaveError::io(format!(
                "{} has no project manifest",
                root.display()
            )));
        }
        let owner = ownership::Ownership::open(&root)?;
        if !owner.read_only() {
            reconcile(&root)?;
        }
        let revision = Mutex::new(head(&root)?.revision);
        let session = Self(Arc::new(Session {
            root,
            owner,
            revision,
        }));
        writes::register(&session);
        Ok(session)
    }

    /// Canonical project directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.0.root
    }
    pub(crate) fn authored_target(&self, path: &Path) -> bool {
        writes::relative_path(self.root(), path).is_some_and(|rel| {
            ![
                regia_core::brand::PROJECT_STATE_DIR,
                regia_core::brand::LEGACY_PROJECT_STATE_DIR,
                ".git",
            ]
            .iter()
            .any(|prefix| rel.starts_with(prefix))
        })
    }

    /// Identity of the writer, including when this session opened read-only.
    #[must_use]
    pub fn holder(&self) -> &Holder {
        &self.0.owner.holder
    }
    /// Whether this session must refuse project writes.
    #[must_use]
    pub fn read_only(&self) -> bool {
        self.0.owner.read_only()
    }
    /// Revision loaded or last committed by this session.
    #[must_use]
    pub fn revision(&self) -> u64 {
        *self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Notice for a read-only open or a stale local writer takeover.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        if self.read_only() {
            return Some(SaveError::ReadOnly(self.holder().clone()).to_string());
        }
        self.0.owner.stale.as_ref().map(|h| {
            format!(
                "Took over the stale project lock from {} on {} (PID {}).",
                h.user, h.host, h.pid
            )
        })
    }
    /// Checks ownership and compares the on-disk revision without making any filesystem change.
    pub fn check_revision(&self) -> Result<u64, SaveError> {
        let lock = self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.checked_head(*lock).map(|head| head.revision)
    }
    fn checked_head(&self, loaded: u64) -> Result<Manifest, SaveError> {
        self.0.owner.check()?;
        let disk = head(self.root())?;
        if disk.revision != loaded {
            return Err(SaveError::Conflict {
                loaded,
                disk: disk.revision,
            });
        }
        Ok(disk)
    }

    /// Saves project-relative files in one revision. A missing payload deletes a file.
    /// Each successful revision has its own immutable checkpoint and BLAKE3 objects.
    pub fn save(&self, changes: &BTreeMap<String, Option<Vec<u8>>>) -> Result<u64, SaveError> {
        self.save_at(None, changes)
    }

    /// Copies the project's authored files into a new sibling project and saves the supplied
    /// in-memory edits there as revision one. The source can have a revision conflict.
    /// The destination parent must already exist outside the source. A failed copy is discarded.
    pub fn save_as(
        &self,
        dest: &Path,
        changes: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<u64, SaveError> {
        let _guard = self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.0.owner.check()?;
        let dest = std::path::absolute(dest).map_err(SaveError::io)?;
        let parent = dest
            .parent()
            .ok_or_else(|| SaveError::io("choose a new project directory"))?;
        let parent = parent.canonicalize().map_err(SaveError::io)?;
        if parent.starts_with(self.root()) || dest.try_exists().map_err(SaveError::io)? {
            return Err(SaveError::io(
                "choose a new project directory outside the original",
            ));
        }
        let source_revision = head(self.root())?.revision;
        crate::project::duplicate_project_with(self.root(), &dest, |staging| {
            let finish = || -> Result<(), SaveError> {
                let disk = head(self.root())?.revision;
                if disk != source_revision {
                    return Err(SaveError::Conflict {
                        loaded: source_revision,
                        disk,
                    });
                }
                let copy = Self::open(staging)?;
                copy.save(changes)?;
                Ok(())
            };
            finish().map_err(std::io::Error::other)
        })
        .map_err(|err| SaveError::io(err.message))?;
        Ok(1)
    }

    fn save_at(
        &self,
        expected: Option<u64>,
        changes: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<u64, SaveError> {
        let root = self.root();
        let mut lock = self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expected = expected.unwrap_or(*lock);
        let mut next = self.checked_head(expected)?;
        if expected != *lock {
            return Err(SaveError::Conflict {
                loaded: expected,
                disk: *lock,
            });
        }
        reconcile(root)?;
        next.revision = lock
            .checked_add(1)
            .ok_or_else(|| SaveError::io("project revision exhausted"))?;
        if storage::checkpoint_path(root, next.revision)?
            .try_exists()
            .map_err(SaveError::io)?
        {
            return Err(SaveError::io(
                "next revision already has a checkpoint. Reopen a consistent project history.",
            ));
        }
        regia_core::project_save_format::check_file_keys(
            next.files
                .keys()
                .filter(|key| !changes.contains_key(*key))
                .chain(changes.keys()),
        )
        .map_err(SaveError::io)?;
        let mut targets = Vec::with_capacity(changes.len());
        for (key, bytes) in changes {
            check_key(key).map_err(SaveError::io)?;
            let path = storage::path(root, key)?;
            if let Some(holder) = crate::atomic_write::locked_by_other(&path) {
                return Err(SaveError::io(format!(
                    "{}: locked_by_other ({holder})",
                    path.display()
                )));
            }
            targets.push((key, path, bytes.as_deref()));
        }
        let mut before = BTreeMap::new();
        let mut writes = Vec::new();
        for (key, path, bytes) in targets {
            let old = storage::read(&path, u64::MAX)?;
            let previous = old
                .as_deref()
                .map(|data| storage::store(root, data))
                .transpose()?;
            let unchanged = old.as_deref() == bytes;
            let updated = if unchanged {
                previous.clone()
            } else {
                writes.push((path, bytes));
                bytes.map(|data| storage::store(root, data)).transpose()?
            };
            before.insert(key.clone(), previous);
            if let Some(hash) = updated {
                next.files.insert(key.clone(), hash);
            } else {
                next.files.remove(key);
            }
        }
        let manifest = storage::encode(&next)?;
        let pending = Pending {
            format_version: VERSION,
            revision: *lock,
            before,
            manifest_digest: storage::store(root, &manifest)?,
        };
        let journal = storage::path(root, storage::PENDING)?;
        let head_path = storage::path(root, storage::HEAD)?;
        self.checked_head(expected)?;
        storage::replace(&journal, Some(&storage::encode(&pending)?))?;
        let publish = || {
            for (path, bytes) in writes {
                storage::replace(&path, bytes)?;
            }
            storage::replace(&head_path, Some(&manifest))
        };
        if let Err(err) = publish() {
            reconcile(root)?;
            return Err(err);
        }
        #[cfg(test)]
        if std::env::var("REGIA_GUARD_TEST_ACTION").as_deref() == Ok("published") {
            std::process::exit(90);
        }
        *lock = next.revision;
        storage::checkpoint(root, next.revision, &manifest)?;
        storage::replace(&journal, None)?;
        Ok(*lock)
    }

    pub(crate) fn reload_revision(&self) -> Result<(), SaveError> {
        let mut loaded = self
            .0
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.read_only() {
            self.0.owner.check()?;
            reconcile(self.root())?;
        }
        *loaded = head(self.root())?.revision;
        Ok(())
    }

    pub(crate) fn state(&self) -> Value {
        json!({"read_only": self.read_only(),"holder":self.holder(),"revision": self.revision(),"notice": self.notice()})
    }
}

/// Whether the world has opened a project held by another session.
#[must_use]
pub fn is_read_only(world: &World) -> bool {
    world
        .get_resource::<ProjectSession>()
        .is_some_and(ProjectSession::read_only)
}

pub(crate) fn check_path(path: &Path) -> Result<(), SaveError> {
    if let Some((session, _)) = writes::lookup(path) {
        session.check_revision()?;
    }
    Ok(())
}

/// Per-user metadata may live inside a project when a host redirects its config directory.
/// Respect that project's lease without turning a preference write into an authored revision.
pub(crate) fn write_user_state(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some((session, _)) = writes::lookup(path) {
        session.0.owner.check()?;
    }
    crate::atomic_write::install(path, bytes, false)
}

/// Saves the project as a new one at `dest`: `manifest` as its settings file, with the unsaved edits of the open level.
pub(crate) fn settings_save_as(world: &mut World, dest: &Path, manifest: Vec<u8>) -> Result<u64, String> {
    let session = world
        .get_resource::<ProjectSession>()
        .cloned()
        .ok_or("no open project")?;
    let key = crate::project_settings::manifest_path(session.root())
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("invalid project filename")?
        .to_owned();
    let mut changes = if world.contains_resource::<crate::level_io::OpenLevel>() {
        crate::level_io::level_changes(world, &session)?
    } else {
        BTreeMap::new()
    };
    changes.insert(key, Some(manifest));
    session.save_as(dest, &changes).map_err(String::from)
}

pub(crate) fn precheck(world: &World) -> Result<(), SaveError> {
    if let Some(guard) = world.get_resource::<ProjectSession>() {
        guard.check_revision()?;
    }
    Ok(())
}

/// Preserves structured transaction errors across older editor hooks that return text.
pub(crate) fn rpc_failure(
    world: &World,
    message: String,
    fallback: impl FnOnce(String) -> RpcError,
) -> RpcError {
    if !world.contains_resource::<ProjectSession>() {
        return fallback(message);
    }
    if let Err(err) = precheck(world) {
        return err.rpc();
    }
    if let Some(reason) = message.strip_prefix("project_save_failed: ") {
        return SaveError::io(reason).rpc();
    }
    fallback(message)
}

pub(crate) fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    vec![
        (
            MethodSchema {
                name: "editor.project_lock",
                tool: "project_lock",
                description: "Read the open project's writer, read-only state, takeover notice and loaded save revision.",
                params: &[],
                result: "{ read_only, holder: { user, host, pid, format_version }, revision, notice }",
                mutating: false,
                permission: Permission::Read,
            },
            |world, _| {
                world
                    .get_resource::<ProjectSession>()
                    .map(ProjectSession::state)
                    .ok_or_else(|| RpcError::not_found("no project is open", "open a project first"))
            },
        ),
        (
            MethodSchema {
                name: "editor.save_project_as",
                tool: "save_project_as",
                description: "Copy the project's source and save the edited level and its sidecars in a new project. Keeps the source open.",
                params: &[ParamSchema {
                    name: "dest",
                    kind: "string",
                    required: true,
                    description: "New project folder outside the original under an allowed output root.",
                }],
                result: "{ root, revision }",
                mutating: true,
                permission: Permission::Assets,
            },
            |world, params| {
                let dest = params
                    .get("dest")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("dest must name a new project directory"))?;
                let dest = crate::agent_ext::allowed_request_path(world, "dest", dest)?;
                if let Some(refusal) = crate::prefab_edit::level_save_refusal(world) {
                    return Err(RpcError::invalid_params(refusal));
                }
                let revision = crate::level_io::save_level_copy(world, &dest).map_err(|error| {
                    RpcError::new(
                        regia_agent::protocol::INVALID_PARAMS,
                        "project_save_failed",
                        error,
                        "choose a new folder outside the source project",
                    )
                })?;
                Ok(json!({"root":dest,"revision":revision}))
            },
        ),
    ]
}

/// Whether an editor has ever opened the project at `root` for writing: its lease and revisions
/// are there. Without them nobody holds the project, and opening a session would create them.
pub(crate) fn try_has_state(root: &Path) -> Result<bool, String> {
    storage::has_state(root).map_err(|err| err.to_string())
}

/// Recover a pending save before inspecting the project, retaining the lease through adoption.
/// A live writer may still be replacing files, so its interim manifest cannot be inspected.
pub(crate) fn recover_pending(world: &World, root: &Path) -> Result<Option<ProjectSession>, String> {
    if storage::record(root, storage::PENDING)
        .map_err(|err| err.to_string())?
        .is_none()
    {
        return Ok(None);
    }
    let session = for_open(world, root)?;
    session.check_revision().map_err(|err| err.to_string())?;
    session.reload_revision().map_err(|err| err.to_string())?;
    Ok(Some(session))
}

pub(crate) fn for_open(world: &World, root: &Path) -> Result<ProjectSession, String> {
    if let Some(session) = world
        .get_resource::<ProjectSession>()
        .filter(|s| s.root() == root && !s.read_only())
    {
        return Ok(session.clone());
    }
    ProjectSession::open(root).map_err(|err| err.to_string())
}
