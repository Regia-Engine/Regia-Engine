// SPDX-License-Identifier: MPL-2.0
//! `assets.redirects { to? }` and `assets.remove_redirect { from }` (ADR-14445, ADR-14505,
//! `book/agents/asset-redirects.md`, guide topic `asset-redirects`): the project's asset path
//! redirect table `assets/.redirects.ron` of `regia_asset::redirects`. A move in the editor or
//! `regia_asset::project_ops::move_asset` records the old path there so a reference that still
//! names it resolves to the moved asset; these methods list the table and drop a redirect once
//! nothing names the old path.

use regia_app::prelude::*;
use serde_json::{Value, json};

use regia_asset::redirects::{REDIRECTS_FILE, Redirects, RedirectsError, redirect_key};

use crate::protocol::{self, RpcError};

const LIST: &str = "assets.redirects";
const REMOVE: &str = "assets.remove_redirect";

/// The project-relative path of the table the methods read and write.
fn table_rel() -> String {
    format!("assets/{REDIRECTS_FILE}")
}

/// `redirects_invalid` for a table that does not read or parse.
fn invalid(method: &str, error: &RedirectsError) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "redirects_invalid",
        format!("{method}: {error}"),
        "fix or delete assets/.redirects.ron (docs/formats/asset-redirects-ron.md); a cycle or a newer \
         version is refused, nothing was changed",
    )
}

/// The table's rows as `{ from, id, to }`, sorted by `from`.
fn rows<'a>(entries: impl Iterator<Item = (&'a str, &'a regia_asset::redirects::Redirect)>) -> Vec<Value> {
    entries
        .map(|(from, r)| json!({ "from": from, "id": r.id.to_string(), "to": r.to }))
        .collect()
}

/// `assets.redirects { to? }`: the project's redirect table, answering
/// `{ file, count, redirects: [{ from, id, to }] }`. `count` is the whole table's size; with `to`
/// (a path under `assets/`, the prefix may be left out) `redirects` lists only the old paths that
/// lead to that asset.
///
/// # Errors
/// - `F0002`: a parameter has the wrong type.
/// - `redirects_invalid`: the table does not read or parse (a cycle, a newer version, bad text).
pub fn list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let to = crate::params::opt_str(params, "to")?
        .filter(|s| !s.is_empty())
        .map(redirect_key);
    let root = crate::req_path::project_root(world);
    let table = Redirects::load(&root).map_err(|e| invalid(LIST, &e))?;
    let listed = rows(
        table
            .iter()
            .filter(|(_, r)| to.as_deref().is_none_or(|to| r.to == to)),
    );
    Ok(json!({
        "file": table_rel(),
        "count": table.len(),
        "redirects": listed,
    }))
}

/// `assets.remove_redirect { from }`: drops the redirect for the old path `from` (under
/// `assets/`, the prefix may be left out), saves the table (an empty table removes the file) and
/// reloads the asset server's redirects, answering `{ from, removed, count }`. A path with no
/// redirect answers `removed: false` and writes nothing.
///
/// # Errors
/// - `F0002`: `from` is missing or a parameter has the wrong type.
/// - `redirects_invalid`: the table does not read or parse; nothing is written.
/// - `redirects_write_failed`: the table could not be saved.
pub fn remove(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let from = crate::params::opt_str(params, "from")?
        .filter(|s| !s.trim().is_empty())
        .map(redirect_key)
        .ok_or_else(|| {
            RpcError::invalid_params(format!(
                "{REMOVE}: `from` (the old asset path, e.g. assets/old/rock.png) is required"
            ))
        })?;
    let root = crate::req_path::project_root(world);
    let mut table = Redirects::load(&root).map_err(|e| invalid(REMOVE, &e))?;
    let removed = table.remove(&from);
    if removed {
        table.save(&root).map_err(|e| {
            RpcError::new(
                protocol::INTERNAL_ERROR,
                "redirects_write_failed",
                format!("{REMOVE}: {e}"),
                "check assets/ is writable and the disk has space",
            )
        })?;
        if let Some(mut server) = world.get_resource_mut::<regia_asset::AssetServer>() {
            server.reload_redirects();
        }
    }
    Ok(json!({
        "from": from,
        "removed": removed,
        "count": table.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_asset::AssetId;
    use regia_core::id::Guid;

    fn id(n: u128) -> AssetId {
        AssetId(Guid::from_u128(n))
    }

    fn temp_project(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("regia-agent-redirects-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap_or_else(|e| panic!("{e}")); // invariant: test-only temp dir
        dir
    }

    fn world_at(root: &std::path::Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        world
    }

    #[test]
    fn lists_filters_and_removes_redirects() {
        let root = temp_project("list");
        let mut table = Redirects::new();
        table.insert("assets/old/rock.png", id(1), "assets/rock.png");
        table.insert("assets/older/rock.png", id(1), "assets/rock.png");
        table.insert("assets/old/tree.glb", id(2), "assets/tree.glb");
        table.save(&root).unwrap_or_else(|e| panic!("{e}")); // invariant: test-only temp dir
        let mut world = world_at(&root);

        let all = list(&mut world, &json!({})).unwrap_or_else(|e| panic!("{e:?}")); // invariant: test
        assert_eq!(all["file"], "assets/.redirects.ron");
        assert_eq!(all["count"], 3);
        assert_eq!(all["redirects"][0]["from"], "assets/old/rock.png");
        assert_eq!(all["redirects"][0]["to"], "assets/rock.png");

        let to_rock = list(&mut world, &json!({ "to": "rock.png" })).unwrap_or_else(|e| panic!("{e:?}")); // invariant: test
        assert_eq!(to_rock["count"], 3);
        assert_eq!(to_rock["redirects"].as_array().map(Vec::len), Some(2));

        let gone = remove(&mut world, &json!({ "from": "old/rock.png" })).unwrap_or_else(|e| panic!("{e:?}")); // invariant: test
        assert_eq!(
            gone,
            json!({ "from": "assets/old/rock.png", "removed": true, "count": 2 })
        );
        let again =
            remove(&mut world, &json!({ "from": "assets/old/rock.png" })).unwrap_or_else(|e| panic!("{e:?}")); // invariant: test
        assert_eq!(again["removed"], false);
        let reloaded = Redirects::load(&root).unwrap_or_else(|e| panic!("{e}")); // invariant: test
        assert_eq!(reloaded.len(), 2);
        assert!(reloaded.get("assets/old/rock.png").is_none());

        remove(&mut world, &json!({ "from": "assets/older/rock.png" })).unwrap_or_else(|e| panic!("{e:?}")); // invariant: test
        remove(&mut world, &json!({ "from": "assets/old/tree.glb" })).unwrap_or_else(|e| panic!("{e:?}")); // invariant: test
        assert!(
            !Redirects::path_in(&root).exists(),
            "an empty table removes the file"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bad_table_or_a_missing_from_is_refused() {
        let root = temp_project("bad");
        let path = Redirects::path_in(&root);
        std::fs::write(&path, b"(format_version: 1, redirects: [").unwrap_or_else(|e| panic!("{e}")); // invariant: test
        let mut world = world_at(&root);
        let err = list(&mut world, &json!({})).err().map(|e| e.data);
        assert_eq!(
            err.flatten()
                .and_then(|d| d["code"].as_str().map(str::to_string))
                .as_deref(),
            Some("redirects_invalid")
        );
        let err = remove(&mut world, &json!({ "from": "assets/a.png" }))
            .err()
            .map(|e| e.data);
        assert_eq!(
            err.flatten()
                .and_then(|d| d["code"].as_str().map(str::to_string))
                .as_deref(),
            Some("redirects_invalid")
        );
        assert_eq!(
            std::fs::read(&path).unwrap_or_default(),
            b"(format_version: 1, redirects: [".to_vec(),
            "a refused table is left as it was"
        );
        assert!(remove(&mut world, &json!({})).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
