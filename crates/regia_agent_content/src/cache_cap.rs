// SPDX-License-Identifier: MPL-2.0
//! `platform.cache_cap`: the user disk-cache cap (ADR-8011, book `agents/user-cache-cap.md`).
//!
//! A call with no parameters reports the cap and the size of the mounted cache. `enforce`
//! deletes oldest unpinned files until the tree fits. `cap_gib` stores the gibibyte setting.

use regia_ecs::prelude::*;
use regia_platform::{MountPoint, Vfs, VfsPath};
use serde_json::{Value, json};

use crate::protocol::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};

/// `platform.cache_cap`.
#[doc(hidden)]
pub fn cache_cap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("platform.cache_cap", params, &[])?;
    let enforce = crate::params::opt_bool(params, "enforce")?.unwrap_or(false);
    let cap_gib = crate::params::opt_u64(params, "cap_gib")?;
    let (cap_bytes, source, setting_gib) = if let Some(gib) = cap_gib {
        let Ok(gib) = u32::try_from(gib) else {
            return Err(bad_params());
        };
        if let Some(user) = host(world, MountPoint::User) {
            let path = user.join(regia_platform::cache_cap::SETTING_FILE_NAME);
            if let Err(err) = regia_platform::cache_cap::write_setting_file(&path, gib) {
                tracing::warn!(
                    target: "regia_agent",
                    error = %err,
                    "platform.cache_cap could not write the setting file"
                );
                return Err(io_error());
            }
        }
        regia_platform::cache_cap::resolve_cap(Some(gib))
    } else {
        regia_platform::cache_cap::resolve_cap(None)
    };
    if let Some(cache) = host(world, MountPoint::Cache) {
        regia_platform::cache_cap::bind_root(&cache);
    }
    let (evicted_files, evicted_bytes) = if enforce {
        match regia_platform::cache_cap::enforce_now() {
            Ok(report) => (report.removed_count, report.removed_bytes),
            Err(err) => {
                tracing::warn!(target: "regia_agent", error = %err, "platform.cache_cap could not scan the cache");
                return Err(io_error());
            }
        }
    } else {
        (0, 0)
    };
    let root = regia_platform::cache_cap::bound_root();
    let (bytes, files) = match &root {
        Some(root) => match regia_platform::cache_cap::measure(root) {
            Ok(measured) => measured,
            Err(err) => {
                tracing::warn!(target: "regia_agent", error = %err, "platform.cache_cap could not measure the cache");
                return Err(io_error());
            }
        },
        None => (0, 0),
    };
    let cap_gib_json = if cap_bytes.is_multiple_of(regia_platform::cache_cap::GIB) {
        json!(cap_bytes / regia_platform::cache_cap::GIB)
    } else {
        Value::Null
    };
    Ok(json!({
        "cap_bytes": cap_bytes,
        "cap_gib": cap_gib_json,
        "source": source.as_str(),
        "setting_gib": setting_gib,
        "root": root.map(|path| path.to_string_lossy().into_owned()),
        "bytes": bytes,
        "files": files,
        "over_cap": bytes > cap_bytes,
        "pinned": regia_platform::cache_cap::pinned_count(),
        "enforced": enforce,
        "evicted_files": evicted_files,
        "evicted_bytes": evicted_bytes,
    }))
}

fn host(world: &World, mount: MountPoint) -> Option<std::path::PathBuf> {
    world
        .get_resource::<Vfs>()
        .and_then(|vfs| vfs.host_path(&VfsPath::root(mount)))
}

fn bad_params() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "cache_cap_bad_params",
        "platform.cache_cap: cap_gib must be a whole number of gibibytes from 0 through 4294967295",
        "Pass cap_gib as an integer. 0 clears the setting and uses the default cap.",
    )
}

fn io_error() -> RpcError {
    RpcError::new(
        INTERNAL_ERROR,
        "cache_cap_io",
        "platform.cache_cap: the cache or its setting file could not be read or written",
        "Check that the user directory and the cache directory are writable.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_platform::DirMount;

    #[test]
    fn a_gib_setting_is_reported_and_a_huge_value_is_refused() {
        let mut world = World::new();
        let value = cache_cap(&mut world, &json!({ "cap_gib": 7 })).expect("a gibibyte setting is valid");
        assert_eq!(value["setting_gib"], 7);
        let source = value["source"].as_str().expect("source is a string");
        assert!(
            source == "setting" || source == "env_bytes" || source == "env_gib",
            "source {source}"
        );
        if source == "setting" {
            assert_eq!(value["cap_bytes"], json!(7 * regia_platform::cache_cap::GIB));
            assert_eq!(value["cap_gib"], 7);
        }
        assert_eq!(value["enforced"], false);
        assert_eq!(value["evicted_files"], 0);
        let err = cache_cap(&mut world, &json!({ "cap_gib": u64::MAX })).expect_err("u64::MAX is not a u32");
        let code = err
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("cache_cap_bad_params"));
    }

    #[test]
    fn enforce_on_a_mounted_cache_reports_the_root_and_does_not_panic() {
        let dir = regia_test_utils::TempDir::new("agent-cache-cap");
        std::fs::write(dir.path().join("keep.bin"), [1_u8; 32]).expect("write a cache file");
        let mut world = World::new();
        let mut vfs = Vfs::new();
        vfs.mount(MountPoint::Cache, DirMount::writable(dir.path()));
        world.insert_resource(vfs);
        let value = cache_cap(&mut world, &json!({ "enforce": true })).expect("enforce reports");
        assert_eq!(value["enforced"], true);
        assert_eq!(value["evicted_files"], 0, "the default cap is far above 32 bytes");
        assert_eq!(value["files"], 1);
        assert!(value["root"].is_string());
        assert_eq!(value["over_cap"], false);
    }

    #[test]
    fn an_empty_call_reports_without_enforcing() {
        let mut world = World::new();
        let value = cache_cap(&mut world, &json!({})).expect("a report does not need a cache mount");
        assert_eq!(value["enforced"], false);
        assert_eq!(value["evicted_files"], 0);
        assert!(value["cap_bytes"].as_u64().is_some_and(|bytes| bytes > 0));
        assert!(value.get("source").is_some());
        assert!(value.get("pinned").is_some());
    }
}
