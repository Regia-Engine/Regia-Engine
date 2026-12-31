// SPDX-License-Identifier: MPL-2.0
//! `editor.write_health`: what this editor's file replaces tolerated on the volumes it writes to, and
//! which cooked caches still wait for a published set to be moved into place (ADR-16777).

use std::path::Path;

use regia_core::atomic_file::{ToleratedCount, write_health};
use serde_json::{Value, json};

/// The platforms whose cooked cache holds a set that a stopped cook published, sorted.
fn waiting_sets(project: &Path) -> Vec<String> {
    let cooked = regia_core::brand::project_state_dir(project).join("cooked");
    let mut platforms: Vec<String> = std::fs::read_dir(cooked)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join(regia_asset::cook_set::PUBLISH_DIR).is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    platforms.sort();
    platforms
}

fn tolerated(count: &ToleratedCount) -> Value {
    json!({
        "count": count.count,
        "last": count.last.as_ref().map(|last| json!({ "path": last.path, "error": last.error })),
    })
}

pub(crate) fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    use regia_agent::schema::{MethodSchema, Permission};
    vec![(
        MethodSchema {
            name: "editor.write_health",
            tool: "write_health",
            description: "What saves tolerated on this volume (no flush, no permission bits, a target in use) and which cooked caches wait for a published set to be moved into place.",
            params: &[],
            result: "{ sync_unsupported: { count, last }, mode_skipped: { count, last }, rename_retried: { count, last }, waiting_sets: [platform] }",
            mutating: false,
            permission: Permission::Read,
        },
        |world, _| {
            let health = write_health();
            let waiting = world
                .get_resource::<crate::agent_ext::EditorProject>()
                .and_then(|project| project.root.as_deref())
                .map(waiting_sets)
                .unwrap_or_default();
            Ok(json!({
                "sync_unsupported": tolerated(&health.sync_unsupported),
                "mode_skipped": tolerated(&health.mode_skipped),
                "rename_retried": tolerated(&health.rename_retried),
                "waiting_sets": waiting,
            }))
        },
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_method_names_the_platforms_with_a_waiting_set() {
        let dir = regia_test_utils::TempDir::new("write-health");
        let cooked = dir.join(".regia/cooked");
        for path in ["linux", "windows/.cook-publish/set", "android/.cook-publish/set"] {
            std::fs::create_dir_all(cooked.join(path)).expect("cache dir");
        }
        let mut app = regia_app::App::new();
        app.world_mut().insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.to_path_buf()),
        });
        let (_, handler) = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(method, _)| method.name == "editor.write_health")
            .expect("registered");
        let health = handler(app.world_mut(), &json!({})).expect("health");
        assert_eq!(health["waiting_sets"], json!(["android", "windows"]));
        assert!(health["sync_unsupported"]["count"].is_u64());

        app.world_mut()
            .insert_resource(crate::agent_ext::EditorProject { root: None });
        let health = handler(app.world_mut(), &json!({})).expect("health without a project");
        assert_eq!(health["waiting_sets"], json!([]));
    }
}
