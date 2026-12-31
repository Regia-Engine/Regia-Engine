// SPDX-License-Identifier: MPL-2.0
//! A file or a folder swapped between the check and the open. The swap runs from a hook at that
//! exact point, so no timing is involved.
#![cfg(test)]

use std::path::{Path, PathBuf};

use regia_test_utils::path_escapes::{PathEscapes, symlink_dir, symlink_file};

use super::{enter_call, read, read_to_string, rename, swap_after_check, write};
use crate::req_path::{project_file_in, project_path_in};

const FILE: &str = "guard.statetree.ron";
const TREE: &str =
    r#"(format_version: 2, root: "Root", states: [(name: "Root", children: ["Idle"]), (name: "Idle")])"#;

/// The escape fixture plus `own.statetree.ron` and `sub/guard.statetree.ron` in the project, or
/// `None` where the host makes no symlinks.
fn fixture() -> Option<(regia_test_utils::TempDir, PathEscapes)> {
    let temp = regia_test_utils::TempDir::new("confined-fs");
    let table = PathEscapes::new(temp.path(), FILE, TREE.as_bytes());
    std::fs::write(table.project().join("own.statetree.ron"), TREE).expect("own file");
    std::fs::write(table.project().join("sub").join(FILE), TREE).expect("sub file");
    if symlink_file(&table.secret_file(), &table.project().join("probe")).is_err() {
        println!("skipped: no symlinks here");
        return None;
    }
    Some((temp, table))
}

/// Puts a symlink to the secret file where `path` is.
fn swap_file(table: &PathEscapes, path: &Path) {
    let (secret, path) = (table.secret_file(), path.to_path_buf());
    swap_after_check(move || {
        std::fs::remove_file(&path).expect("unlink");
        symlink_file(&secret, &path).expect("link");
    });
}

/// Moves the folder `sub` aside and puts a symlink to the outside folder in its place.
fn swap_folder(table: &PathEscapes) {
    let (outside, project): (PathBuf, PathBuf) = (table.outside().into(), table.project().into());
    swap_after_check(move || {
        std::fs::rename(project.join("sub"), project.join("sub-moved")).expect("move");
        symlink_dir(&outside, &project.join("sub")).expect("link");
    });
}

fn assert_swapped<T: std::fmt::Debug>(what: &str, result: std::io::Result<T>) {
    let error = result.expect_err(what);
    assert!(error.to_string().contains("path_swapped"), "{what}: {error}");
}

#[test]
fn a_file_swapped_for_a_symlink_after_the_check_is_not_read() {
    let Some((_temp, table)) = fixture() else { return };
    let _call = enter_call();
    let path = project_file_in(table.project(), "path", "own.statetree.ron").expect("inside");
    swap_file(&table, &path);
    assert_swapped("read", read(&path));
    std::fs::remove_file(&path).expect("unlink");
    std::fs::write(&path, TREE).expect("own file again");
    swap_file(&table, &path);
    assert_swapped("read_to_string", read_to_string(&path));
}

/// Another regular file put there is as wrong as a link: it is not the file that was checked.
#[test]
fn a_file_swapped_for_another_file_after_the_check_is_not_read() {
    let Some((_temp, table)) = fixture() else { return };
    let _call = enter_call();
    let path = project_file_in(table.project(), "path", "own.statetree.ron").expect("inside");
    let (secret, target) = (table.secret_file(), path.clone());
    swap_after_check(move || {
        std::fs::remove_file(&target).expect("unlink");
        std::fs::hard_link(&secret, &target).expect("hard link");
    });
    assert_swapped("read", read(&path));
}

#[test]
fn a_folder_swapped_for_a_symlink_after_the_check_is_not_read() {
    let Some((_temp, table)) = fixture() else { return };
    let _call = enter_call();
    let path = project_file_in(table.project(), "path", "sub/guard.statetree.ron").expect("inside");
    swap_folder(&table);
    assert_swapped("read", read(&path));
}

#[test]
fn a_write_in_place_does_not_follow_a_swap() {
    let Some((_temp, table)) = fixture() else { return };
    let _call = enter_call();
    let path = project_path_in(table.project(), "path", "own.statetree.ron").expect("inside");
    swap_file(&table, &path);
    assert_swapped("write", write(&path, "changed"));
    table.assert_outside_untouched("file swapped before a write");
}

/// A new file: the folder it goes into is swapped, so the exclusive create lands outside. Nothing is
/// written into it and it is taken away again.
#[test]
fn a_new_file_does_not_land_behind_a_swapped_folder() {
    let Some((_temp, table)) = fixture() else { return };
    let _call = enter_call();
    let path = project_path_in(table.project(), "path", "sub/new.statetree.ron").expect("inside");
    swap_folder(&table);
    assert_swapped("write", write(&path, "changed"));
    table.assert_outside_untouched("folder swapped before a create");
}

#[test]
fn a_rename_reports_a_swapped_folder() {
    let Some((_temp, table)) = fixture() else { return };
    let _call = enter_call();
    let path = project_path_in(table.project(), "path", "sub/guard.statetree.ron").expect("inside");
    let tmp = table.project().join("sub/guard.statetree.ron.new");
    std::fs::write(&tmp, "changed").expect("temp");
    swap_folder(&table);
    assert_swapped("rename", rename(&tmp, &path));
    table.assert_outside_untouched("folder swapped before a rename");
}
