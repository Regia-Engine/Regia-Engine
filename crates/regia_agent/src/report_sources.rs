// SPDX-License-Identifier: MPL-2.0
//! Local artifact inventory with pipeline-cache payload validation and upload authorization
//! (`diagnostics.report_sources`, ADR-8058, ADR-11556).

use regia_ecs::prelude::World;
use regia_framework::report_sources::{
    ReportSourceDirs, ReportSourceKind, ReportSourceOptions, validate_pipeline_cache,
};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, PERMISSION_DENIED, RpcError};
use crate::schema::Permission;

fn key_json(key: &regia_render::pipeline_cache::PipelineCacheKey) -> Value {
    json!({
        "backend": key.backend,
        "vendor": key.vendor,
        "device": key.device,
        "driver": key.driver,
        "driver_info": key.driver_info,
        "wgpu_version": key.wgpu_version,
        "shader_hash": key.shader_hash,
    })
}

/// Fail-closed upload authorization: requires a non-read-only agent profile with `tools`
/// permission AND a `CrashReporter` resource with explicit user consent and a valid endpoint
/// (`CrashReporter::enabled()`), and a caller whose own scope, run grant or seat includes `tools`.
fn is_upload_authorized(world: &mut World) -> bool {
    let agent_ok = world
        .get_resource::<crate::AgentPermissions>()
        .is_some_and(|perms| !perms.config.read_only && perms.allows(Permission::Tools));
    let host_ok = world
        .get_resource::<regia_crash::CrashReporter>()
        .is_some_and(regia_crash::CrashReporter::enabled);
    agent_ok
        && host_ok
        && crate::scope::check_caller_permission(world, "diagnostics.report_sources", Permission::Tools)
            .is_ok()
}

fn is_safe_cache_name(name: &str) -> bool {
    !name.is_empty()
        && name.starts_with("pipelines-")
        && name.ends_with(".fpc")
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.contains("..")
        && !name.chars().any(char::is_control)
}

fn unauthorized_error() -> RpcError {
    RpcError::new(
        PERMISSION_DENIED,
        "report_sources_unauthorized",
        "caller is not authorized to accept or upload pipeline-cache sources",
        "grant `tools` in .regia/agent.toml (read_only = false) and enable CrashReporter consent/endpoint",
    )
}

fn invalid_payload_error(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "report_sources_invalid_payload",
        message,
        "ensure the pipeline cache file is a regular FPCH file with a matching length and blake3 checksum",
    )
}

/// Lists the configured artifact inventory without accepting caller-supplied paths, validates
/// pipeline-cache payloads, and enforces upload authorization before accepting cache keys
/// (ADR-8058, ADR-11556).
pub(crate) fn report_sources(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("diagnostics.report_sources", params, &[])?;
    let authorize_upload = crate::params::opt_bool(params, "authorize_upload")?.unwrap_or(false);
    let cache_name = crate::params::opt_str(params, "cache_name")?;
    let dirs = ReportSourceDirs::from_world(world);
    let options = ReportSourceOptions::default();
    let caller_authorized = is_upload_authorized(world);

    if authorize_upload || cache_name.is_some() {
        if !caller_authorized {
            return Err(unauthorized_error());
        }
        let Some(cache_dir) = &dirs.pipeline_cache else {
            return Err(invalid_payload_error("no pipeline_cache directory is configured"));
        };
        let targets: Vec<std::path::PathBuf> = if let Some(name) = cache_name {
            if !is_safe_cache_name(name) {
                return Err(invalid_payload_error(
                    "cache_name must be a single pipelines-*.fpc file name",
                ));
            }
            vec![cache_dir.join(name)]
        } else {
            let scan = ReportSourceDirs {
                pipeline_cache: Some(cache_dir.clone()),
                ..ReportSourceDirs::default()
            }
            .list(&options);
            scan.artifacts
                .into_iter()
                .filter(|a| a.kind == ReportSourceKind::PipelineCache)
                .map(|a| a.path)
                .collect()
        };
        if targets.is_empty() {
            return Err(invalid_payload_error("no pipeline cache files to validate"));
        }
        let mut accepted = Vec::with_capacity(targets.len());
        for path in &targets {
            let validated =
                validate_pipeline_cache(path, &options).map_err(|err| invalid_payload_error(err.message))?;
            accepted.push(json!({
                "path": path.to_string_lossy(),
                "payload_bytes": validated.payload_bytes,
                "blake3": validated.blake3_hex,
                "pipeline_key": key_json(&validated.key),
            }));
        }
        let report = dirs.list(&options);
        let path_str = |p: &Option<std::path::PathBuf>| p.as_ref().map(|p| p.to_string_lossy().into_owned());
        return Ok(json!({
            "directories": {
                "logs": path_str(&report.directories.logs),
                "crashes": path_str(&report.directories.crashes),
                "feedback": path_str(&report.directories.feedback),
                "pipeline_cache": path_str(&report.directories.pipeline_cache),
            },
            "upload_authorized": true,
            "uploaded": false,
            "accepted_cache_keys": accepted,
            "count": report.artifacts.len(),
            "truncated": report.truncated,
        }));
    }

    let report = dirs.list(&options);
    let mut extra_issues: Vec<Value> = Vec::new();
    let mut artifacts = Vec::with_capacity(report.artifacts.len());
    for artifact in &report.artifacts {
        if artifact.kind == ReportSourceKind::PipelineCache {
            let validation = validate_pipeline_cache(&artifact.path, &options);
            let (payload_valid, key_value) = match validation {
                Ok(validated) => {
                    if caller_authorized {
                        (true, key_json(&validated.key))
                    } else {
                        extra_issues.push(json!({
                            "path": artifact.path.to_string_lossy(),
                            "code": "report_sources_unauthorized",
                            "message": "caller is not authorized to accept or upload pipeline-cache keys",
                        }));
                        (true, Value::Null)
                    }
                }
                Err(err) => {
                    extra_issues.push(json!({
                        "path": artifact.path.to_string_lossy(),
                        "code": err.code,
                        "message": err.message,
                    }));
                    (false, Value::Null)
                }
            };
            artifacts.push(json!({
                "kind": artifact.kind.as_str(),
                "path": artifact.path.to_string_lossy(),
                "bytes": artifact.bytes,
                "modified_unix_ms": artifact.modified_unix_ms,
                "pipeline_key": key_value,
                "payload_valid": payload_valid,
                "upload_authorized": payload_valid && caller_authorized,
            }));
        } else {
            artifacts.push(json!({
                "kind": artifact.kind.as_str(),
                "path": artifact.path.to_string_lossy(),
                "bytes": artifact.bytes,
                "modified_unix_ms": artifact.modified_unix_ms,
                "pipeline_key": Value::Null,
            }));
        }
    }
    let mut issues: Vec<Value> = report
        .issues
        .iter()
        .map(|issue| {
            json!({
                "path": issue.path.to_string_lossy(), "code": issue.code, "message": issue.message,
            })
        })
        .collect();
    issues.extend(extra_issues);
    let path = |p: &Option<std::path::PathBuf>| p.as_ref().map(|p| p.to_string_lossy().into_owned());
    Ok(json!({
        "directories": {
            "logs": path(&report.directories.logs),
            "crashes": path(&report.directories.crashes),
            "feedback": path(&report.directories.feedback),
            "pipeline_cache": path(&report.directories.pipeline_cache),
        },
        "upload_authorized": caller_authorized,
        "count": artifacts.len(),
        "artifacts": artifacts,
        "issues": issues,
        "truncated": report.truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::App;
    use regia_platform::{DirMount, MountPoint, Vfs};
    use regia_test_utils::{TempDir, write_atomic};

    #[test]
    fn report_sources_dispatch_lists_the_mounted_log_directory_read_only() {
        let dir = TempDir::new("agent-report-sources");
        write_atomic(&dir.join("session.log"), b"log").expect("log");
        let feedback_dir = TempDir::new("agent-report-sources-feedback");
        let dump = feedback_dir.join("native-crash-1600000000000.dmp");
        write_atomic(&dump, b"preserved dump").expect("fallback dump");
        let mut vfs = Vfs::new();
        vfs.mount(MountPoint::Logs, DirMount::writable(dir.path()));
        let mut app = App::new();
        app.insert_resource(vfs);
        app.insert_resource(regia_framework::feedback::FeedbackConfig {
            dir: Some(feedback_dir.to_path_buf()),
            ..Default::default()
        });
        app.insert_resource(crate::AgentPermissions {
            config: crate::AgentConfig::fail_closed(),
            source: None,
        });
        let result =
            crate::dispatch::call_in_process(app.world_mut(), "diagnostics.report_sources", json!({}))
                .expect("synchronous")
                .expect("read-only query");
        assert_eq!(
            result["directories"]["logs"],
            dir.path().to_string_lossy().as_ref()
        );
        assert!(
            result["artifacts"]
                .as_array()
                .expect("array")
                .iter()
                .any(|artifact| artifact["kind"] == "log"
                    && artifact["path"] == dir.join("session.log").to_string_lossy().as_ref()
                    && artifact["bytes"] == 3
                    && artifact["pipeline_key"].is_null())
        );
        assert!(
            result["artifacts"]
                .as_array()
                .expect("array")
                .iter()
                .any(|artifact| artifact["kind"] == "crash"
                    && artifact["path"] == dump.to_string_lossy().as_ref()
                    && artifact["bytes"] == 14
                    && artifact["pipeline_key"].is_null())
        );
        assert_eq!(
            std::fs::read(dir.join("session.log")).expect("still there"),
            b"log"
        );
    }

    #[test]
    fn report_sources_refuses_caller_supplied_paths() {
        let mut app = App::new();
        let error = crate::dispatch::call_in_process(
            app.world_mut(),
            "diagnostics.report_sources",
            json!({"path": "/"}),
        )
        .expect("synchronous")
        .expect_err("no arbitrary paths");
        assert_eq!(error.code, crate::protocol::INVALID_PARAMS);
    }

    /// The profile holds `tools`, but the caller's tool scope, its seat or its run grant does not:
    /// none of them may be told the pipeline cache is theirs to upload.
    #[test]
    fn upload_authorization_needs_the_callers_own_tools_permission() {
        fn world() -> World {
            let mut world = World::new();
            world.insert_resource(crate::AgentPermissions {
                config: crate::AgentConfig {
                    permissions: ["read", "tools"].map(str::to_owned).into(),
                    ..crate::AgentConfig::default()
                },
                source: None,
            });
            world.insert_resource(regia_crash::CrashReporter {
                endpoint: "https://crash.example/upload".into(),
                consent: true,
                ..Default::default()
            });
            world
        }
        let ask = |world: &mut World| report_sources(world, &json!({ "authorize_upload": true }));
        let refused = |world: &mut World, who: &str| {
            let error = ask(world).expect_err(who);
            assert_eq!(error.code, PERMISSION_DENIED, "{who}");
        };
        // The master agent gets past the permission check, to the cache this world does not have.
        let master = ask(&mut world()).expect_err("no cache is configured");
        assert_eq!(
            master.data.expect("data")["code"],
            "report_sources_invalid_payload"
        );

        let mut scoped = world();
        scoped.insert_resource(crate::scope::AgentCaller(std::sync::Arc::new(
            crate::scope::ToolScope::new("reader", [Permission::Read], vec!["diagnostics.*".into()]),
        )));
        refused(&mut scoped, "a scoped tool");

        for (seat, name) in [("assist", "assist"), ("off", "off")] {
            let dir = regia_test_utils::unique_temp_dir("report-sources-seat");
            std::fs::write(dir.join("Regia.toml"), format!("[agent]\nseat = \"{seat}\"\n"))
                .expect("manifest");
            let mut assistant = world();
            assistant.insert_resource(crate::AgentSettings {
                project_dir: Some(dir),
            });
            assistant.insert_resource(crate::seat::AssistantContext { id: 1 });
            refused(&mut assistant, name);
        }

        let mut granted = world();
        let grants = crate::automation::AutomationTokens::new(std::path::PathBuf::new());
        grants.issue_device_launch("run-grant".into());
        granted.insert_resource(grants.lookup("run-grant").expect("grant"));
        refused(&mut granted, "a run grant");
    }
}
