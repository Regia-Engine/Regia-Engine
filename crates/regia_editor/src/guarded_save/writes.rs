// SPDX-License-Identifier: MPL-2.0
//! Routes legacy path-only save hooks through an open project's session.
//! A compound document save collects its authored writes into a single publication.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::{ProjectSession, SaveError, Session, storage};

static OPEN: Mutex<Vec<Weak<Session>>> = Mutex::new(Vec::new());

struct Batch {
    session: ProjectSession,
    changes: BTreeMap<String, Option<Vec<u8>>>,
}

thread_local! {
    static BATCH: RefCell<Option<Batch>> = const { RefCell::new(None) };
}

pub(super) fn register(session: &ProjectSession) {
    let mut open = OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    open.retain(|weak| weak.strong_count() != 0);
    open.push(Arc::downgrade(&session.0));
}

fn under(root: &Path, path: &Path) -> Option<PathBuf> {
    crate::path_norm::strip_prefix_fold(root, path, crate::path_norm::FOLD_CASE)
}

/// Resolves the deepest existing ancestor, including when a Save As target has no parent yet.
fn resolved_path(path: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors() {
        if let Ok(base) = ancestor.canonicalize() {
            return Some(base.join(path.strip_prefix(ancestor).ok()?));
        }
    }
    None
}

pub(super) fn relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    under(root, path).or_else(|| resolved_path(path).and_then(|full| under(root, &full)))
}

pub(super) fn lookup(path: &Path) -> Option<(ProjectSession, PathBuf)> {
    let open = OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if open.iter().all(|s| s.strong_count() == 0) {
        return None;
    }
    let path = std::path::absolute(path).ok()?;
    let candidates: Vec<_> = open.iter().filter_map(Weak::upgrade).collect();
    drop(open);
    let find = |path: &Path| {
        candidates
            .iter()
            .filter_map(|s| {
                let rel = under(&s.root, path)?;
                Some((ProjectSession(s.clone()), rel))
            })
            .max_by_key(|(s, _)| (s.root().components().count(), s.read_only()))
    };
    find(&path).or_else(|| resolved_path(&path).and_then(|path| find(&path)))
}

fn change(path: &Path, bytes: Option<&[u8]>) -> Result<(), String> {
    let active = BATCH.with_borrow(|slot| {
        slot.as_ref()
            .and_then(|b| relative_path(b.session.root(), path).map(|rel| (b.session.clone(), rel)))
    });
    if active.is_none() && BATCH.with_borrow(Option::is_some) {
        return Err(SaveError::io("a compound project save contains a path outside the project").into());
    }
    let Some((session, rel)) = active.or_else(|| lookup(path)) else {
        return storage::replace_bytes(path, bytes);
    };
    if session.read_only() {
        return Err(SaveError::ReadOnly(session.holder().clone()).into());
    }
    let key = rel
        .to_str()
        .ok_or_else(|| SaveError::io("non-UTF-8 project path"))?
        .replace(std::path::MAIN_SEPARATOR, "/");
    let mut components = key.split('/');
    if components
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case(".regia") || part.eq_ignore_ascii_case(".ferrite"))
        && components
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case("guarded"))
    {
        return Err(SaveError::io("reserved project save metadata").into());
    }
    if (key.starts_with(".regia/") || key.starts_with(".ferrite/"))
        && !regia_core::project_save_format::is_cooked_payload(&key)
    {
        if BATCH.with_borrow(Option::is_some) {
            return Err(SaveError::io("editor state is not an authored save payload").into());
        }
        session.0.owner.check()?;
        return storage::replace_bytes(&storage::path(session.root(), &key)?, bytes);
    }
    regia_core::project_save_format::check_key(&key).map_err(SaveError::io)?;
    let mut change = Some((key, bytes.map(<[u8]>::to_vec)));
    BATCH.with_borrow_mut(|slot| {
        if let Some(batch) = slot
            && Arc::ptr_eq(&batch.session.0, &session.0)
            && let Some((key, value)) = change.take()
        {
            batch.changes.insert(key, value);
        }
    });
    if let Some(change) = change {
        session.save(&BTreeMap::from([change]))?;
    }
    Ok(())
}

pub(crate) fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::atomic_write::guard_direct_write(path)?;
    change(path, Some(bytes))
}

/// Removes `path` through its project session. A file someone else holds a git LFS lock on stays.
pub(crate) fn remove_file(path: &Path) -> Result<(), String> {
    crate::atomic_write::guard_remove(path)?;
    change(path, None)
}

/// Whether a document's directory exists or a staged payload will create it on commit.
pub(crate) fn has_output_directory(dir: &Path) -> bool {
    dir.as_os_str().is_empty()
        || dir.is_dir()
        || BATCH.with_borrow(|slot| {
            let Some(batch) = slot else { return false };
            let Some(rel) = relative_path(batch.session.root(), dir) else {
                return false;
            };
            batch.changes.iter().any(|(key, bytes)| {
                bytes.is_some()
                    && Path::new(key)
                        .parent()
                        .is_some_and(|parent| parent.starts_with(&rel))
            })
        })
}

pub(crate) fn capture<T, E: From<SaveError>>(
    session: Option<&ProjectSession>,
    action: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let Some(session) = session else {
        return action();
    };
    let expected = session.check_revision()?;
    let (out, changes) = collect(session, action)?;
    session.save_at(Some(expected), &changes)?;
    Ok(out)
}

type Changes = BTreeMap<String, Option<Vec<u8>>>;

pub(crate) fn collect<T, E: From<SaveError>>(
    session: &ProjectSession,
    action: impl FnOnce() -> Result<T, E>,
) -> Result<(T, Changes), E> {
    session.0.owner.check()?;
    if BATCH.with_borrow(|slot| slot.is_some()) {
        return Err(SaveError::io("nested guarded save").into());
    }
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            BATCH.set(None);
        }
    }
    let _clear = Clear;
    BATCH.set(Some(Batch {
        session: session.clone(),
        changes: BTreeMap::new(),
    }));
    let out = action()?;
    let batch = BATCH
        .take()
        .ok_or_else(|| SaveError::io("missing guarded save"))?;
    Ok((out, batch.changes))
}
