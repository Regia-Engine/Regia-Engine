// SPDX-License-Identifier: MPL-2.0
//! Every kit action says how it ejects to Rust (spec 143 § 4.5, ADR-15359): a call descriptor on
//! its `TaskDoc`, or an explicit by-path mark. A kit task with neither fails here, so a new action
//! cannot reach ejected games unmapped.

use regia_ai::{BtTaskRegistry, TaskEject};
use regia_kit::tasks::{KIT_TASKS, register_kit_tasks};

fn check_mappings(registry: &BtTaskRegistry) -> Result<Vec<&'static str>, String> {
    let mut by_path = Vec::new();
    for path in KIT_TASKS {
        let doc = registry.doc(path).ok_or_else(|| format!("{path} has no doc"))?;
        match &doc.eject {
            None => {
                return Err(format!(
                    "{path} has neither an eject descriptor nor a by-path mark"
                ));
            }
            Some(TaskEject::ByPath) => by_path.push(path),
            Some(TaskEject::Call(call)) => {
                assert!(
                    call.function.starts_with("regia_kit::api::"),
                    "{path} maps to `{}`, which is not a kit api function",
                    call.function
                );
                for arg in &call.args {
                    assert!(
                        arg.convert.starts_with("regia_kit::eject::"),
                        "{path} converts an argument with `{}`, which is not a kit conversion",
                        arg.convert
                    );
                }
            }
        }
    }
    Ok(by_path)
}

#[test]
fn every_kit_task_has_an_eject_mapping() {
    let mut registry = BtTaskRegistry::default();
    register_kit_tasks(&mut registry);
    let by_path = check_mappings(&registry).expect("every kit task is mapped");
    // The two actions that take more than one tick keep their state in the registered task.
    assert_eq!(by_path, ["kit::MoveTo", "kit::Wait"]);

    // The list the loop walks is the whole kit: no `kit::` task is registered outside it.
    let mut registered: Vec<&str> = registry
        .task_paths()
        .filter(|path| path.starts_with("kit::"))
        .collect();
    registered.sort_unstable();
    let mut listed = KIT_TASKS.to_vec();
    listed.sort_unstable();
    assert_eq!(registered, listed);
}

/// Removing one descriptor must make the same coverage check fail and name the missing task.
#[test]
fn kit_mapping_check_rejects_a_removed_descriptor() {
    let mut registry = BtTaskRegistry::default();
    register_kit_tasks(&mut registry);
    assert!(check_mappings(&registry).is_ok());
    let mut doc = registry.doc("kit::Damage").expect("damage doc").clone();
    doc.eject = None;
    registry.register_doc("kit::Damage", doc);
    assert_eq!(
        check_mappings(&registry).expect_err("the removed descriptor must be rejected"),
        "kit::Damage has neither an eject descriptor nor a by-path mark"
    );
}
