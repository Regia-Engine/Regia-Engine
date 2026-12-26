// SPDX-License-Identifier: MPL-2.0
//! The lower-layer project creator can validate and write a project without a Tools crate.

#[test]
fn the_shared_creator_writes_and_reports_the_project_files() {
    let parent = regia_test_utils::unique_temp_dir("shared-project-create");
    let request = regia_templates::NewProjectRequest::new("Shared Game", "blank", &parent);
    assert!(request.gameplay.is_none());
    assert!(request.starter.is_none());
    let mut paths = Vec::new();
    let created = regia_templates::create_project(&request, "/engine", "0.8", None, false, &mut |step| {
        assert_eq!(step.done, paths.len() + 1);
        assert!(parent.join("shared_game").join(step.relative_path).is_file());
        paths.push(step.relative_path.to_owned());
    })
    .expect("shared creation");
    assert_eq!(created.crate_name, "shared_game");
    assert!(paths.iter().any(|path| path == "Regia.toml"));
    assert!(created.root.join("game/src/lib.rs").is_file());
    std::fs::remove_dir_all(parent).expect("cleanup");
}
