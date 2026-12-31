// SPDX-License-Identifier: MPL-2.0
//! The state-tree include reader (ADR-3206, ADR-4922) does not read through a link and applies
//! the shared path rule on every host: `..\x`, `C:\x` and `NUL` are not plain file names, since
//! Windows opens them as the parent folder, a drive and a device. The other readers of the crate that
//! take a path from content follow the same rule and stop at a size limit.

use regia_ai::logic::{LogicGraphRef, LogicGraphRefError};
use regia_ai::spatial_query::{SpatialQueryManager, TemplateError};
use regia_ai::state_tree::read_state_tree_include;
use regia_test_utils::unique_temp_dir;

const TREE: &str = "(format_version: 2, root: \"Root\", states: [(name: \"Root\")])";

#[test]
fn an_include_inside_the_project_is_read() {
    let root = unique_temp_dir("st-include-ok");
    std::fs::create_dir_all(root.join("trees")).expect("dir");
    std::fs::write(root.join("trees/guard.statetree.ron"), TREE).expect("tree");
    assert_eq!(
        read_state_tree_include(&root, "trees/guard.statetree.ron").as_deref(),
        Some(TREE)
    );
    assert_eq!(
        read_state_tree_include(&root, "trees\\guard.statetree.ron").as_deref(),
        Some(TREE),
        "`\\` separates folders on every host"
    );
    assert_eq!(
        read_state_tree_include(&root, "trees/missing.statetree.ron"),
        None
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_include_cannot_climb_out_of_the_project() {
    let top = unique_temp_dir("st-include-climb");
    let root = top.join("project");
    std::fs::create_dir_all(&root).expect("dir");
    std::fs::write(top.join("outside.statetree.ron"), TREE).expect("outside");
    let absolute = top.join("outside.statetree.ron").display().to_string();
    for include in [
        "../outside.statetree.ron",
        "trees/../../outside.statetree.ron",
        absolute.as_str(),
    ] {
        assert_eq!(read_state_tree_include(&root, include), None, "{include}");
    }
    let _ = std::fs::remove_dir_all(&top);
}

#[cfg(unix)]
#[test]
fn an_include_cannot_reach_out_through_a_symlink() {
    let top = unique_temp_dir("st-include-link");
    let root = top.join("project");
    let outside = top.join("outside");
    std::fs::create_dir_all(&root).expect("dir");
    std::fs::create_dir_all(&outside).expect("outside");
    std::fs::write(outside.join("x.statetree.ron"), TREE).expect("outside tree");
    std::os::unix::fs::symlink(&outside, root.join("linked")).expect("dir link");
    std::os::unix::fs::symlink(outside.join("x.statetree.ron"), root.join("file.statetree.ron"))
        .expect("file link");
    assert_eq!(read_state_tree_include(&root, "linked/x.statetree.ron"), None);
    assert_eq!(read_state_tree_include(&root, "file.statetree.ron"), None);
    // A link that stays inside the project is fine.
    std::fs::create_dir_all(root.join("real")).expect("real");
    std::fs::write(root.join("real/y.statetree.ron"), TREE).expect("inner tree");
    std::os::unix::fs::symlink(root.join("real"), root.join("alias")).expect("inner link");
    assert_eq!(
        read_state_tree_include(&root, "alias/y.statetree.ron").as_deref(),
        Some(TREE)
    );
    let _ = std::fs::remove_dir_all(&top);
}

/// The Windows path forms as a table, on every host. Each name that is a plain single file name on
/// Linux is planted in the project, so a check that treats it as a name (the old one) reads it;
/// Windows would open the parent folder, a drive, a share, a device or a stream instead.
#[test]
fn windows_path_forms_are_refused_on_every_host() {
    let root = unique_temp_dir("st-include-windows");
    let forms = [
        "..\\outside.statetree.ron",
        "a\\..\\..\\outside.statetree.ron",
        "C:\\outside.statetree.ron",
        "C:outside.statetree.ron",
        "\\\\server\\share\\x.statetree.ron",
        "\\outside.statetree.ron",
        "NUL",
        "con.statetree.ron",
        "COM1.statetree.ron",
        "x.statetree.ron:alt",
        "...\\x.statetree.ron",
        "x.statetree.ron\0",
    ];
    for form in forms {
        if !form.contains(['/', '\0']) {
            let _ = std::fs::write(root.join(form), TREE);
        }
        assert_eq!(read_state_tree_include(&root, form), None, "{form:?}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// More than the largest definition file the crate reads.
const TOO_LARGE: usize = 1024 * 1024 + 1;

const QUERY: &str =
    "(format_version: 1, name: \"q\", item_type: Point, generator: Ring(radius: 1.0, count: 1))";

/// A spatial-query template named by a request is a project file of a bounded size.
#[test]
fn a_query_template_stays_in_the_project_and_under_the_size_limit() {
    let top = unique_temp_dir("sq-template-climb");
    let root = top.join("project");
    std::fs::create_dir_all(&root).expect("dir");
    std::fs::write(root.join("in.spatialquery.ron"), QUERY).expect("inside");
    let outside = top.join("out.spatialquery.ron");
    std::fs::write(&outside, QUERY).expect("outside");
    let mut manager = SpatialQueryManager::default();
    manager.asset_root = root.clone();
    assert_eq!(manager.load_template("in.spatialquery.ron").as_deref(), Ok("q"));
    let absolute = outside.display().to_string();
    for path in ["../out.spatialquery.ron", absolute.as_str()] {
        assert_eq!(
            manager.load_template(path),
            Err(TemplateError::Unknown(path.to_string())),
            "{path}"
        );
    }
    std::fs::write(
        root.join("big.spatialquery.ron"),
        format!("{QUERY}{}", " ".repeat(TOO_LARGE)),
    )
    .expect("big");
    assert!(matches!(
        manager.load_template("big.spatialquery.ron"),
        Err(TemplateError::Unknown(_))
    ));
    let _ = std::fs::remove_dir_all(&top);
}

#[cfg(unix)]
#[test]
fn a_query_template_cannot_reach_out_through_a_symlink() {
    let top = unique_temp_dir("sq-template-link");
    let root = top.join("project");
    std::fs::create_dir_all(root.join("real")).expect("dir");
    std::fs::write(top.join("out.spatialquery.ron"), QUERY).expect("outside");
    std::fs::write(root.join("real/in.spatialquery.ron"), QUERY).expect("inside");
    std::os::unix::fs::symlink(
        top.join("out.spatialquery.ron"),
        root.join("link.spatialquery.ron"),
    )
    .expect("link out");
    std::os::unix::fs::symlink(
        root.join("real/in.spatialquery.ron"),
        root.join("alias.spatialquery.ron"),
    )
    .expect("link in");
    let mut manager = SpatialQueryManager::default();
    manager.asset_root = root;
    assert!(matches!(
        manager.load_template("link.spatialquery.ron"),
        Err(TemplateError::Unknown(_))
    ));
    assert_eq!(
        manager.load_template("alias.spatialquery.ron").as_deref(),
        Ok("q"),
        "a link inside the project is fine"
    );
    let _ = std::fs::remove_dir_all(&top);
}

/// The definition a logic graph reference names is a project file of a bounded size.
#[test]
fn a_logic_graph_reference_stays_under_the_size_limit() {
    const GRAPH: &str = "(format_version: 1)";
    let root = unique_temp_dir("logic-ref-size");
    std::fs::create_dir_all(&root).expect("dir");
    std::fs::write(root.join("a.logic.ron"), GRAPH).expect("graph");
    std::fs::write(
        root.join("big.logic.ron"),
        format!("{GRAPH}{}", " ".repeat(TOO_LARGE)),
    )
    .expect("big");
    assert!(LogicGraphRef::new("a.logic.ron").definition(&root).is_ok());
    for path in ["big.logic.ron", "missing.logic.ron"] {
        let got = LogicGraphRef::new(path).definition(&root);
        assert!(
            matches!(got, Err(LogicGraphRefError::Unreadable { .. })),
            "{path}: {got:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn a_logic_graph_reference_cannot_reach_out_through_a_symlink() {
    const GRAPH: &str = "(format_version: 1)";
    let top = unique_temp_dir("logic-ref-link");
    let root = top.join("project");
    std::fs::create_dir_all(root.join("real")).expect("dir");
    std::fs::write(top.join("out.logic.ron"), GRAPH).expect("outside");
    std::fs::write(root.join("real/in.logic.ron"), GRAPH).expect("inside");
    std::os::unix::fs::symlink(top.join("out.logic.ron"), root.join("link.logic.ron")).expect("link out");
    std::os::unix::fs::symlink(root.join("real/in.logic.ron"), root.join("alias.logic.ron"))
        .expect("link in");
    let got = LogicGraphRef::new("link.logic.ron").definition(&root);
    assert!(matches!(got, Err(LogicGraphRefError::BadPath(_))), "{got:?}");
    let got = LogicGraphRef::new("alias.logic.ron").definition(&root);
    assert!(got.is_ok(), "a link inside the project is fine: {got:?}");
    let _ = std::fs::remove_dir_all(&top);
}

/// A state-tree include over the size limit is not read.
#[test]
fn an_include_over_the_size_limit_is_not_read() {
    let root = unique_temp_dir("st-include-size");
    std::fs::create_dir_all(&root).expect("dir");
    std::fs::write(
        root.join("big.statetree.ron"),
        format!("{TREE}{}", " ".repeat(TOO_LARGE)),
    )
    .expect("big");
    assert_eq!(read_state_tree_include(&root, "big.statetree.ron"), None);
    let _ = std::fs::remove_dir_all(&root);
}
