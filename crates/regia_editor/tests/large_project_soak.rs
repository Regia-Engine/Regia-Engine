// SPDX-License-Identifier: MPL-2.0
//! Large-project editor soak (plan § 2.4, M18; ADR-11220, `book/agents/large-project-soak.md`).
//!
//! The real `regia-editor --headless --no-gpu` opens a project generated in a `unique_temp_dir`
//! with fixed counts (`ProjectSpec::STANDARD`: 20 000 assets in 200 folders, 4 levels of 10 000
//! entities) and runs the fixed command list. The crash counter must stay 0, every call must
//! answer a result, and the editor must exit 0 after `agent.shutdown`. Steps are counted, never
//! timed: the only clock is the hang bound, which bounds a wedged editor.
//!
//! A second test plants a kill of the editor mid-list and checks the counter sees exactly that
//! one crash, relaunches and finishes the list, so a driver that stopped counting fails here.
//!
//! ```text
//! cargo test -p regia_editor --test large_project_soak -- --nocapture
//! ```

use std::path::{Path, PathBuf};

use regia_editor::large_project_soak::{
    GeneratedProject, PlantedFault, ProjectSpec, SoakOptions, SoakStep, command_list, generate_project, run,
};
use regia_test_utils::unique_temp_dir;

/// The editor under test (cross-built test executables can point at one beside them).
fn editor_binary() -> PathBuf {
    std::env::var_os("REGIA_EDITOR_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_regia-editor").into())
        .into()
}

/// Files under `dir`, recursively.
fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .map_while(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() { count_files(&path) } else { 1 }
        })
        .sum()
}

/// The generated project, removed on drop (also when an assertion fails).
struct Project(GeneratedProject);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0.root);
    }
}

fn generate(tag: &str, spec: &ProjectSpec) -> Project {
    let root = unique_temp_dir(tag);
    let project = Project(generate_project(&root, spec).unwrap_or_else(|e| panic!("generate {tag}: {e}")));
    // Never in the source tree.
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .canonicalize()
        .expect("canonical workspace");
    let canonical = project.0.root.canonicalize().expect("canonical project");
    assert!(
        !canonical.starts_with(&source),
        "the soak project {} is inside the source tree {}",
        canonical.display(),
        source.display()
    );
    project
}

#[test]
fn the_large_project_soak_runs_the_fixed_command_list_with_zero_crashes() {
    let spec = ProjectSpec::STANDARD;
    let project = generate("large-project-soak", &spec);
    let root = &project.0.root;
    assert_eq!(
        count_files(&root.join("assets")),
        spec.assets + spec.levels,
        "fixed asset count on disk"
    );

    let steps = command_list(&project.0);
    let report = run(&project.0, &steps, &SoakOptions::new(editor_binary()));
    eprintln!("[large_project_soak] {}", report.to_json());

    assert_eq!(report.crashes, 0, "crash counter: {:?}", report.crash_log);
    assert_eq!(report.aborted, None, "{report:?}");
    assert_eq!(report.steps_run, steps.len(), "every step ran");
    assert_eq!(
        report.ok,
        steps.len() as u64,
        "every call answered a result: {:?}",
        report.errors
    );
    assert_eq!(report.internal_errors, 0);
    assert_eq!(report.logged_panics, 0, "no `panicked at` in the editor's stderr");
    assert_eq!(report.launches, 1, "one editor for the whole list");
    assert_eq!(report.exit_code, Some(0), "clean exit after agent.shutdown");
    assert!(report.passed(), "{}", report.to_json());

    // The edits reached disk: each level holds its marker (spawn, undo, redo, save).
    for (n, level) in project.0.levels.iter().enumerate() {
        let text = std::fs::read_to_string(root.join(level)).unwrap_or_else(|e| panic!("{level}: {e}"));
        assert!(
            text.contains(&format!("Soak marker {n}")),
            "{level} keeps its marker"
        );
        assert!(
            text.contains(&regia_editor::large_project_soak::entity_name(
                spec.entities_per_level - 1
            )),
            "{level} keeps its last generated entity"
        );
    }
}

#[test]
fn a_planted_editor_kill_counts_one_crash_and_the_soak_carries_on() {
    let project = generate("large-project-soak-plant", &ProjectSpec::SMALL);
    let mut steps = command_list(&project.0);
    // After the first level opened (`agent.hello`, status, two content calls, open_level).
    let plant_at = 5;
    assert_eq!(steps[plant_at - 1].label(), "editor.open_level");
    steps.insert(plant_at, SoakStep::Plant(PlantedFault::KillEditor));
    let calls = steps.len() as u64 - 1;

    let report = run(&project.0, &steps, &SoakOptions::new(editor_binary()));
    eprintln!("[large_project_soak] planted: {}", report.to_json());

    assert_eq!(
        report.crashes, 1,
        "exactly the planted crash: {:?}",
        report.crash_log
    );
    assert_eq!(
        report.crash_log[0].step,
        plant_at + 1,
        "counted at the first call after the kill"
    );
    assert_eq!(report.launches, 2, "a new editor carried on");
    assert_eq!(report.steps_run, steps.len(), "the list ran to its end");
    assert_eq!(report.aborted, None, "{report:?}");
    assert_eq!(report.exit_code, Some(0), "the second editor exited cleanly");
    assert_eq!(report.internal_errors, 0);
    // The call that met the dead editor answered nothing; the rest answered (a result or an error).
    let errors: u64 = report.errors.values().sum();
    assert_eq!(report.ok + errors, calls - 1, "{}", report.to_json());
    assert!(!report.passed(), "a crash fails the soak");
}
