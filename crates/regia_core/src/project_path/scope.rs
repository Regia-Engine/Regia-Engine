// SPDX-License-Identifier: MPL-2.0
//! The paths one caller resolved, remembered with the roots they were checked against (ADR-16773).
//!
//! A resolver answers a path and the caller opens it later, often in another function that no longer
//! knows the roots. While a [`ResolveScope`] is alive on a thread, every path the resolvers of the
//! parent module accept there is kept, and [`recheck`] repeats the containment check for it (or for a
//! file beside or below it) at the moment of the open. Outside a scope nothing is kept, and
//! [`recheck`] answers `None`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::{ProjectPathError, check_under_roots};

type RootSets = Vec<Rc<[PathBuf]>>;

/// The accepted paths of one scope.
#[derive(Debug, Default)]
struct Accepted {
    /// Root sets by accepted path.
    paths: HashMap<PathBuf, RootSets>,
    /// Root sets by the folder an accepted path lies in: its temp file and its sidecar go there.
    folders: HashMap<PathBuf, RootSets>,
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static SCOPES: RefCell<Vec<Accepted>> = const { RefCell::new(Vec::new()) };
}

/// Keeps the paths resolved on this thread until it is dropped. Scopes nest: an inner one starts
/// empty and the outer one's paths return when it ends.
#[derive(Debug)]
#[must_use = "the scope ends when this is dropped"]
pub struct ResolveScope {
    // The scope is this thread's.
    _not_send: PhantomData<*const ()>,
}

impl ResolveScope {
    /// Opens a scope on the calling thread.
    pub fn enter() -> Self {
        SCOPES.with_borrow_mut(|scopes| scopes.push(Accepted::default()));
        Self {
            _not_send: PhantomData,
        }
    }
}

impl Drop for ResolveScope {
    fn drop(&mut self) {
        // `try_with`: a scope may be dropped while the thread's storage goes away.
        let _ = SCOPES.try_with(|scopes| scopes.borrow_mut().pop());
    }
}

/// Keeps `path`, accepted under `roots`, in the innermost scope.
pub(super) fn accept(path: &Path, roots: &[PathBuf]) {
    fn add(sets: &mut RootSets, roots: &[PathBuf]) {
        if !sets.iter().any(|set| **set == *roots) {
            sets.push(roots.into());
        }
    }
    SCOPES.with_borrow_mut(|scopes| {
        let Some(scope) = scopes.last_mut() else {
            return;
        };
        add(scope.paths.entry(path.to_path_buf()).or_default(), roots);
        // The folder around a root is not the caller's.
        if let Some(folder) = path.parent()
            && !roots.iter().any(|root| root == path)
        {
            add(scope.folders.entry(folder.to_path_buf()).or_default(), roots);
        }
    });
}

/// The root sets that hold for `path`: those of an accepted path it equals or lies below, and those
/// of an accepted path in the same folder.
fn root_sets(path: &Path) -> RootSets {
    SCOPES.with_borrow(|scopes| {
        let Some(scope) = scopes.last() else {
            return Vec::new();
        };
        let above = path.ancestors().filter_map(|p| scope.paths.get(p));
        let beside = path.parent().and_then(|folder| scope.folders.get(folder));
        above.chain(beside).flatten().cloned().collect()
    })
}

fn check(sets: &RootSets, path: &Path) -> Option<Result<PathBuf, ProjectPathError>> {
    let mut answer = None;
    for roots in sets {
        let checked = check_under_roots(roots, path);
        let done = checked.is_ok();
        answer = Some(checked);
        if done {
            break;
        }
    }
    answer
}

/// Checks `path` again under the roots its resolver used: the canonical form of its deepest existing
/// ancestor (of the path itself when it exists). `None` when no scope is open, or nothing resolved in
/// it covers `path`.
///
/// # Errors
/// Inside the `Some`: as [`super::check_under_root`].
#[must_use]
pub fn recheck(path: &Path) -> Option<Result<PathBuf, ProjectPathError>> {
    check(&root_sets(path), path)
}

/// [`recheck`] for the folder that holds the entry `path`, whatever the entry is: a rename replaces
/// the entry, and a link there is replaced and not followed.
///
/// # Errors
/// As [`recheck`].
#[must_use]
pub fn recheck_folder(path: &Path) -> Option<Result<PathBuf, ProjectPathError>> {
    check(&root_sets(path), path.parent()?)
}

#[cfg(test)]
mod tests {
    use super::super::{resolve_in_roots, resolve_write};
    use super::*;

    #[test]
    fn a_scope_remembers_the_path_its_folder_and_what_lies_below() {
        let temp = regia_test_utils::TempDir::new("resolve-scope");
        let base = temp.path();
        let root = base.join("root");
        std::fs::create_dir_all(root.join("a")).expect("root");
        let file = root.join("a/x.ron");
        // No scope: nothing is kept.
        resolve_write(&root, "a/x.ron").expect("inside");
        assert_eq!(recheck(&file), None);

        let outer = ResolveScope::enter();
        assert_eq!(recheck(&file), None, "resolved before the scope");
        resolve_write(&root, "a/x.ron").expect("inside");
        let folder = root.join("a").canonicalize().expect("folder");
        for covered in [file.clone(), root.join("a/x.ron.new"), file.join("below")] {
            assert_eq!(recheck(&covered), Some(Ok(folder.clone())), "{covered:?}");
        }
        assert_eq!(recheck_folder(&file), Some(Ok(folder)));
        assert_eq!(recheck(&root.join("other.ron")), None);
        {
            let _inner = ResolveScope::enter();
            assert_eq!(recheck(&file), None, "an inner scope starts empty");
        }
        assert!(recheck(&file).is_some());

        // A root itself: what lies below is covered, what lies beside is not.
        resolve_in_roots(std::slice::from_ref(&root), root.to_str().expect("utf8")).expect("the root");
        assert!(recheck(&root.join("other.ron")).is_some());
        assert_eq!(recheck(&base.join("beside.ron")), None);
        drop(outer);
        assert_eq!(recheck(&file), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_recheck_sees_a_folder_that_became_a_link() {
        let temp = regia_test_utils::TempDir::new("resolve-scope-link");
        let base = temp.path();
        let (root, outside) = (base.join("root"), base.join("outside"));
        std::fs::create_dir_all(root.join("a")).expect("root");
        std::fs::create_dir_all(&outside).expect("outside");
        let _scope = ResolveScope::enter();
        let file = resolve_write(&root, "a/x.ron").expect("inside");
        std::fs::remove_dir(root.join("a")).expect("rmdir");
        std::os::unix::fs::symlink(&outside, root.join("a")).expect("link");
        assert_eq!(recheck(&file), Some(Err(ProjectPathError::Escapes)));
        assert_eq!(recheck_folder(&file), Some(Err(ProjectPathError::Escapes)));
    }
}
