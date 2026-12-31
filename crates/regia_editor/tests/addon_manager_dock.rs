// SPDX-License-Identifier: MPL-2.0
//! Tests for R2 (add-on manager in Extensions panel), R5 (per-tool dock tabs and saved extension
//! tabs) and R6 (start-on-open allowlist in `Regia.toml [extensions]` with safe-mode skip)
//! (ADR-15350).

use std::path::Path;

use crossbeam_channel::Sender;
use egui_dock::DockState;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::addon_manager::AddonManagerConfig;
use regia_editor::editor_layout::{LayoutDoc, LayoutNode};
use regia_editor::extension::panel::{ExtensionsPanelState, extensions_panel};
use regia_editor::safe_mode::SafeMode;
use regia_editor::shell::Panel;
use regia_editor::tools::host::ToolHost;
use regia_editor::tools::manifest::ManifestSource;
use regia_editor::tools::panel::{tool_view_panel, tool_view_tab_title};
use semver::Version;
use serde_json::{Value, json};

struct Agent {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Agent {
    fn with_project(project: Option<&Path>) -> Self {
        let mut app = App::new();
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: project.map(Path::to_path_buf),
        });
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.add_plugins(regia_agent::AgentPlugin);
        app.world_mut().spawn(regia_platform::PrimaryWindow);
        regia_editor::quit::install(&mut app);
        regia_editor::agent_ext::install(app.world_mut());
        if let Some(root) = project {
            app.world_mut()
                .insert_resource(regia_editor::agent_ext::EditorProject {
                    root: Some(root.to_path_buf()),
                });
        }
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        permissions.config.permissions.insert("build".into());
        permissions.config.permissions.insert("tools".into());
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        let response = loop {
            self.app.update();
            if let Ok(response) = answer.try_recv() {
                break response;
            }
        };
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(result), None) => Ok(result),
            (None, None) => Ok(Value::Null),
        }
    }
}

fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
    output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::epaint::Shape::Text(text) => Some(text.galley.text().to_string()),
            _ => None,
        })
        .collect()
}

fn write_addon_package(
    dir: &Path,
    id: &str,
    name: &str,
    version: &str,
    publisher: &str,
    engine_block: &str,
    extra: &str,
) {
    std::fs::create_dir_all(dir).expect("addon dir");
    let toml = format!(
        "format_version = 1\nid = \"{id}\"\nname = \"{name}\"\nversion = \"{version}\"\npublisher = \"{publisher}\"\nlicence = \"MIT\"\ndescription = \"Out-of-process add-on fixture\"\n{engine_block}\n{extra}\n"
    );
    std::fs::write(dir.join("regia-plugin.toml"), toml).expect("write regia-plugin.toml");
}

/// R5: `Panel::ExtensionPanel` tabs are saved in `editor_layout.ron` as `ext:<id>` and restored
/// into their saved slot instead of vanishing on restart.
#[test]
fn extension_panel_tabs_round_trip_through_layout_doc() {
    let ext = Panel::ExtensionPanel("demo.panel", "Demo Panel");
    let dock = DockState::new(vec![Panel::Viewport, ext]);
    let doc = LayoutDoc::from_dock(&dock);
    assert_eq!(
        doc.root,
        LayoutNode::Tabs {
            tabs: vec!["viewport".to_owned(), "ext:demo.panel".to_owned()],
            active: 0,
        }
    );
    let text = doc.to_text();
    let (restored, report) = LayoutDoc::from_text(&text)
        .expect("parse")
        .to_dock()
        .expect("to_dock");
    assert!(
        report.dropped.is_empty(),
        "saved extension tab must not be dropped: {:?}",
        report.dropped
    );
    let has_ext = restored
        .iter_all_tabs()
        .any(|(_, tab)| matches!(tab, Panel::ExtensionPanel(id, _) if *id == "demo.panel"));
    assert!(has_ext, "restored dock must keep ext:demo.panel");
}

/// R5: `tool:<id>` tabs survive layout save and restore without being dropped.
#[test]
fn tool_view_tab_ids_round_trip_through_layout_doc() {
    let raw = r#"(
        format_version: 4,
        root: Tabs(tabs: ["viewport", "tool:sample-addon"], active: 1),
    )"#;
    let doc = LayoutDoc::from_text(raw).expect("parse");
    let (dock, report) = doc.to_dock().expect("to_dock");
    assert!(
        report.dropped.is_empty(),
        "tool:sample-addon must not be dropped: {:?}",
        report.dropped
    );
    let again = LayoutDoc::from_dock(&dock);
    assert!(
        again.panel_ids().contains(&"tool:sample-addon"),
        "round-tripped layout must preserve tool:sample-addon: {:?}",
        again.panel_ids()
    );
}

/// R5: floating windows and splits keep both `Panel::ToolView` and `Panel::ExtensionPanel`, while
/// malformed or duplicate `tool:` / `ext:` ids are dropped cleanly.
#[test]
fn layout_round_trip_preserves_floating_tool_and_extension_tabs_and_drops_bad_ids() {
    let mut dock = DockState::new(vec![
        Panel::Viewport,
        Panel::ToolView("mesh-helper"),
        Panel::ExtensionPanel("acme.ext", "Acme Ext"),
    ]);
    let _ = dock.add_window(vec![
        Panel::ToolView("float-tool"),
        Panel::ExtensionPanel("acme.float", "Float Ext"),
    ]);
    let doc = LayoutDoc::from_dock(&dock);
    assert_eq!(doc.floating.len(), 1);
    assert_eq!(doc.floating[0].tabs, ["tool:float-tool", "ext:acme.float"]);

    let text = doc.to_text();
    let (restored, report) = LayoutDoc::from_text(&text)
        .expect("parse")
        .to_dock()
        .expect("to_dock");
    assert!(report.dropped.is_empty(), "{:?}", report.dropped);
    assert!(restored.find_tab(&Panel::ToolView("mesh-helper")).is_some());
    assert!(restored.find_tab(&Panel::ToolView("float-tool")).is_some());
    assert!(
        restored
            .iter_all_tabs()
            .any(|(_, t)| matches!(t, Panel::ExtensionPanel(id, _) if *id == "acme.float"))
    );

    let odd = LayoutDoc::from_text(
        r#"(format_version: 4, root: Tabs(tabs: ["viewport", "tool:", "tool:Bad Id", "tool:ok-1", "tool:ok-1", "ext:", "ext:ok.ext", "ext:ok.ext"], active: 0))"#,
    )
    .expect("parse");
    let (_, odd_report) = odd.to_dock().expect("to_dock");
    assert_eq!(
        odd_report.dropped,
        ["tool:", "tool:Bad Id", "tool:ok-1", "ext:", "ext:ok.ext"]
    );
}

/// R5: `editor.tool_view_open` opens a tool's own dock tab (even when missing, so the stub shows).
#[test]
fn tool_view_open_agent_method_queues_tab_for_missing_tool() {
    let project = regia_test_utils::unique_temp_dir("r5-tool-view-open");
    let mut agent = Agent::with_project(Some(&project));
    let answer = agent
        .call("editor.tool_view_open", json!({ "tool": "missing-addon" }))
        .expect("editor.tool_view_open");
    assert_eq!(answer["tool"], "missing-addon");
    assert_eq!(answer["tab_id"], "tool:missing-addon");
    assert_eq!(answer["installed"], false);
    assert_eq!(answer["title"], "missing-addon (not installed)");
    let _ = std::fs::remove_dir_all(&project);
}

/// R5: missing tool draws a "not installed" stub, and an installed tool draws its own view and
/// appears under `Window/Tools` in `editor.menu_list`.
#[test]
fn tool_view_renders_missing_stub_and_installed_view_and_window_menu() {
    let dir = regia_test_utils::unique_temp_dir("r5-tool-view-ui");
    let user_tools = dir.join("user-tools");
    std::fs::create_dir_all(&user_tools).expect("user tools");
    std::fs::write(
        user_tools.join("studio-addon.tool.toml"),
        "format = 1\nid = \"studio-addon\"\nname = \"Studio Add-on\"\nversion = \"1.2.3\"\ndescription = \"External helper\"\n[launch]\nprogram = \"true\"\n",
    )
    .expect("manifest");

    let mut agent = Agent::with_project(Some(&dir));
    {
        let world = agent.app.world_mut();
        let mut host = world.resource_mut::<ToolHost>();
        host.refresh_for_project_from(Some(&dir), &[(user_tools.clone(), ManifestSource::User)]);
    }

    // Missing tool stub renders "not installed".
    let ctx = egui::Context::default();
    assert_eq!(
        tool_view_tab_title(agent.app.world(), "gone-addon"),
        "gone-addon (not installed)"
    );
    let mut missing_out = ctx.run_ui(egui::RawInput::default(), |ui| {
        tool_view_panel(ui, agent.app.world_mut(), "gone-addon");
    });
    missing_out.textures_delta.clear();
    let missing_texts = collect_texts(&missing_out);
    assert!(
        missing_texts
            .iter()
            .any(|t| t.contains("gone-addon") && t.contains("not installed")),
        "missing tool stub must state 'not installed': {missing_texts:?}"
    );

    // Installed tool tab title + body draw its title and Launch button.
    assert_eq!(
        tool_view_tab_title(agent.app.world(), "studio-addon"),
        "Studio Add-on"
    );
    let mut present_out = ctx.run_ui(egui::RawInput::default(), |ui| {
        tool_view_panel(ui, agent.app.world_mut(), "studio-addon");
    });
    present_out.textures_delta.clear();
    let present_texts = collect_texts(&present_out);
    assert!(
        present_texts.iter().any(|t| t == "Studio Add-on"),
        "{present_texts:?}"
    );
    assert!(present_texts.iter().any(|t| t == "Launch"), "{present_texts:?}");

    // Window ▸ Tools menu entry is exposed through editor.menu_list.
    let menus = agent
        .call("editor.menu_list", json!({}))
        .expect("editor.menu_list");
    let window_items = menus["menus"]
        .as_array()
        .expect("menus")
        .iter()
        .find(|m| m["name"] == "Window")
        .and_then(|m| m["items"].as_array())
        .expect("Window items");
    assert!(
        window_items.iter().any(|item| {
            item["path"] == "Window/Tools/Studio Add-on"
                && item["method"] == "editor.tool_view_open"
                && item["params"]["tool"] == "studio-addon"
        }),
        "Window/Tools/Studio Add-on must be in editor.menu_list: {window_items:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// R2: `editor.addon_list` and `editor.addon_update` work offline and refuse network URLs.
#[test]
fn addon_manager_agent_lists_and_refuses_network_updates() {
    let project = regia_test_utils::unique_temp_dir("r2-addon-manager");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"demo\"\n").expect("write");
    let mut agent = Agent::with_project(Some(&project));
    let listed = agent
        .call("editor.addon_list", json!({}))
        .expect("editor.addon_list");
    assert!(listed["addons"].is_array(), "{listed}");
    assert!(listed["engine_version"].is_string(), "{listed}");

    let err = agent
        .call(
            "editor.addon_update",
            json!({ "id": "sample_addon", "source": "https://example.invalid/addon.tar.gz" }),
        )
        .expect_err("network URLs must be refused");
    let code = err
        .data
        .as_ref()
        .and_then(|d| d["code"].as_str())
        .unwrap_or_default();
    assert_eq!(code, "addon_network_disabled", "{err:?}");
    let _ = std::fs::remove_dir_all(&project);
}

/// R2: installed add-ons show in the Extensions panel and `editor.addon_list` with version,
/// publisher, version-check state (`compatible`, `incompatible`, `unchecked`), enable/disable, and
/// offline local Update (with publisher/hash warnings and refusal of bad sources).
#[test]
fn addon_manager_shows_installed_addons_checks_versions_toggles_and_updates_locally() {
    let root = regia_test_utils::unique_temp_dir("r2-full-flow");
    let project = root.join("project");
    let user_ext = root.join("user-extensions");
    let update_src = root.join("update-src");
    let bad_id_src = root.join("bad-id-src");
    let future_src = root.join("future-src");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"Demo\"\n").expect("Regia.toml");

    write_addon_package(
        &user_ext.join("compat_addon"),
        "compat_addon",
        "Compat Add-on",
        "1.0.0",
        "Studio Alpha",
        "[engine]\nmin_version = \"0.9.0\"\nmax_version = \"0.9.9\"",
        "[[editor_tool]]\nmanifest = \"tools/compat-tool.tool.toml\"",
    );
    write_addon_package(
        &user_ext.join("future_addon"),
        "future_addon",
        "Future Add-on",
        "2.0.0",
        "Studio Beta",
        "[engine]\nmin_version = \"9.0.0\"",
        "",
    );
    write_addon_package(
        &user_ext.join("plain_addon"),
        "plain_addon",
        "Plain Add-on",
        "0.5.0",
        "Studio Gamma",
        "",
        "",
    );

    let mut agent = Agent::with_project(Some(&project));
    agent.app.world_mut().insert_resource(AddonManagerConfig {
        user_extensions_dir: Some(user_ext.clone()),
        engine_version: Some(Version::new(0, 9, 4)),
        updater: None,
    });

    let listed = agent.call("editor.addon_list", json!({})).expect("addon_list");
    let addons = listed["addons"].as_array().expect("addons array");
    let find = |id: &str| {
        addons
            .iter()
            .find(|a| a["id"] == id)
            .unwrap_or_else(|| panic!("missing {id} in {listed}"))
    };
    let compat = find("compat_addon");
    assert_eq!(compat["version"], "1.0.0");
    assert_eq!(compat["publisher"], "Studio Alpha");
    assert_eq!(compat["source"], "installed");
    assert_eq!(compat["version_check"]["status"], "compatible");
    assert_eq!(compat["editor_tools"], json!(["compat-tool"]));

    let future = find("future_addon");
    assert_eq!(future["version_check"]["status"], "incompatible");
    assert_eq!(future["state"], "incompatible");

    let plain = find("plain_addon");
    assert_eq!(plain["version_check"]["status"], "unchecked");

    // Extensions panel draws the installed add-ons with publisher, version-check and Update UI.
    let mut panel_state = ExtensionsPanelState::default();
    panel_state.selected = Some("compat_addon".to_owned());
    agent.app.world_mut().insert_resource(panel_state);
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        extensions_panel(ui, agent.app.world_mut());
    });
    output.textures_delta.clear();
    let texts = collect_texts(&output);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("compat_addon") && t.contains("Studio Alpha")),
        "list row shows id, version and publisher: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "Compatible"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Update"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Start on project open"), "{texts:?}");

    // Enable / disable persists to Regia.toml [extensions].
    let enabled = agent
        .call(
            "editor.addon_set_enabled",
            json!({ "id": "compat_addon", "enabled": true }),
        )
        .expect("enable");
    assert_eq!(enabled["enabled"], true);
    let toml_after_enable = std::fs::read_to_string(project.join("Regia.toml")).expect("read");
    assert!(toml_after_enable.contains("compat_addon"), "{toml_after_enable}");

    // Enabling an incompatible add-on is refused with engine_incompatible.
    let err = agent
        .call(
            "editor.addon_set_enabled",
            json!({ "id": "future_addon", "enabled": true }),
        )
        .expect_err("incompatible add-on cannot be enabled");
    assert_eq!(
        err.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("engine_incompatible")
    );

    // Local directory update upgrades version and emits publisher_changed / hash_changed warnings.
    write_addon_package(
        &update_src,
        "compat_addon",
        "Compat Add-on",
        "1.1.0",
        "Studio Alpha New",
        "[engine]\nmin_version = \"0.9.0\"\nmax_version = \"0.9.9\"",
        "",
    );
    let updated = agent
        .call(
            "editor.addon_update",
            json!({ "id": "compat_addon", "source": update_src.display().to_string() }),
        )
        .expect("local update");
    assert_eq!(updated["old_version"], "1.0.0");
    assert_eq!(updated["new_version"], "1.1.0");
    assert_eq!(updated["publisher"], "Studio Alpha New");
    let warnings = updated["warnings"].as_array().expect("warnings");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.starts_with("publisher_changed"))),
        "{updated}"
    );
    assert!(warnings.iter().any(|w| w == "hash_changed"), "{updated}");

    // Mismatched id and incompatible engine updates are refused, leaving v1.1.0 intact.
    write_addon_package(&bad_id_src, "other_addon", "Other", "1.2.0", "Studio", "", "");
    let mismatch = agent
        .call(
            "editor.addon_update",
            json!({ "id": "compat_addon", "source": bad_id_src.display().to_string() }),
        )
        .expect_err("id mismatch");
    assert_eq!(
        mismatch.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("addon_id_mismatch")
    );

    write_addon_package(
        &future_src,
        "compat_addon",
        "Compat Add-on",
        "2.0.0",
        "Studio Alpha New",
        "[engine]\nmin_version = \"9.0.0\"",
        "",
    );
    let incompat_update = agent
        .call(
            "editor.addon_update",
            json!({ "id": "compat_addon", "source": future_src.display().to_string() }),
        )
        .expect_err("incompatible update");
    assert_eq!(
        incompat_update.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("engine_incompatible")
    );

    // Installed copy remained at 1.1.0.
    let after = agent.call("editor.addon_list", json!({})).expect("list after");
    let after_compat = after["addons"]
        .as_array()
        .expect("addons")
        .iter()
        .find(|a| a["id"] == "compat_addon")
        .expect("compat_addon");
    assert_eq!(after_compat["version"], "1.1.0");

    let _ = std::fs::remove_dir_all(&root);
}

/// R6: `editor.addon_start_on_open_set` / `_get` persists `[extensions] start_on_open` in
/// `Regia.toml`, refuses project-only manifests, and skips all entries in safe mode.
#[test]
fn start_on_open_allowlist_and_safe_mode_skip() {
    let project = regia_test_utils::unique_temp_dir("r6-start-on-open");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"demo\"\n").expect("write");
    let project_tools = project.join(".regia/tools");
    std::fs::create_dir_all(&project_tools).expect("project tools dir");
    std::fs::write(
        project_tools.join("proj-only.tool.toml"),
        "format = 1\nid = \"proj-only\"\nname = \"Project Only\"\n[launch]\nprogram = \"true\"\n",
    )
    .expect("project manifest");

    let mut agent = Agent::with_project(Some(&project));
    let set = agent
        .call(
            "editor.addon_start_on_open_set",
            json!({ "ids": ["proj-only", "absent-addon"] }),
        )
        .expect("set start_on_open");
    assert_eq!(set["configured"], json!(["proj-only", "absent-addon"]));
    assert_eq!(set["eligible"], json!([]));
    let skipped = set["skipped"].as_array().expect("skipped array");
    assert!(
        skipped
            .iter()
            .any(|row| row["id"] == "proj-only" && row["reason"] == "project_manifest_refused"),
        "project manifest must be refused: {set}"
    );
    assert!(
        skipped
            .iter()
            .any(|row| row["id"] == "absent-addon" && row["reason"] == "not_installed"),
        "missing add-on must report not_installed: {set}"
    );

    // Safe mode skips every entry and reports `addon_start_on_open` in safe_mode_state.
    agent.app.world_mut().insert_resource(SafeMode::new(true, false));
    let safe_state = agent
        .call("editor.addon_start_on_open_get", json!({}))
        .expect("get in safe mode");
    assert_eq!(safe_state["safe_mode"], true);
    assert_eq!(safe_state["eligible"], json!([]));
    let safe_skipped = safe_state["skipped"].as_array().expect("skipped array");
    assert!(
        safe_skipped.iter().all(|row| row["reason"] == "safe_mode"),
        "safe mode must skip all entries: {safe_state}"
    );
    let sm = agent
        .call("editor.safe_mode_state", json!({}))
        .expect("safe_mode_state");
    assert!(
        sm["skipped"]
            .as_array()
            .expect("skipped")
            .contains(&json!("addon_start_on_open")),
        "{sm}"
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// R6: an installed user tool with `autostart = false` becomes eligible via `start_on_open`, while
/// a project-planted manifest shadowing an installed user tool id is strictly refused.
#[test]
fn start_on_open_allows_installed_user_tool_and_blocks_project_shadow() {
    let root = regia_test_utils::unique_temp_dir("r6-shadow");
    let project = root.join("project");
    let project_tools = project.join(".regia/tools");
    let user_tools = root.join("user-tools");
    std::fs::create_dir_all(&project_tools).expect("project tools");
    std::fs::create_dir_all(&user_tools).expect("user tools");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"Demo\"\n").expect("Regia.toml");

    // Installed user tool (`autostart = false`).
    std::fs::write(
        user_tools.join("user-helper.tool.toml"),
        "format = 1\nid = \"user-helper\"\nname = \"User Helper\"\n[launch]\nprogram = \"true\"\nautostart = false\n",
    )
    .expect("user manifest");
    // Shadowed tool: present in BOTH project and user dirs; project wins discovery and MUST NOT start.
    std::fs::write(
        project_tools.join("shadowed.tool.toml"),
        "format = 1\nid = \"shadowed\"\nname = \"Shadowed (project)\"\n[launch]\nprogram = \"false\"\n",
    )
    .expect("project shadow manifest");
    std::fs::write(
        user_tools.join("shadowed.tool.toml"),
        "format = 1\nid = \"shadowed\"\nname = \"Shadowed (user)\"\n[launch]\nprogram = \"true\"\n",
    )
    .expect("user shadow manifest");

    let mut agent = Agent::with_project(Some(&project));
    {
        let mut host = agent.app.world_mut().resource_mut::<ToolHost>();
        host.refresh_for_project_from(
            Some(&project),
            &[
                (project_tools.clone(), ManifestSource::Project),
                (user_tools.clone(), ManifestSource::User),
            ],
        );
    }
    let plan = agent
        .call(
            "editor.addon_start_on_open_set",
            json!({ "ids": ["user-helper", "shadowed"] }),
        )
        .expect("set start_on_open");
    assert_eq!(plan["eligible"], json!(["user-helper"]), "{plan}");
    assert!(
        plan["skipped"]
            .as_array()
            .expect("skipped")
            .iter()
            .any(|row| row["id"] == "shadowed" && row["reason"] == "project_manifest_refused"),
        "project-shadowed manifest must be refused: {plan}"
    );

    // `ToolHost::take_autostart_with` runs once per project and filters project manifests out.
    let mut host = agent.app.world_mut().resource_mut::<ToolHost>();
    let first = host.take_autostart_with(Some(&project), &["user-helper".to_owned(), "shadowed".to_owned()]);
    assert_eq!(first, ["user-helper"]);
    let second = host.take_autostart_with(Some(&project), &["user-helper".to_owned()]);
    assert!(second.is_empty(), "autostart runs once per project");

    let _ = std::fs::remove_dir_all(&root);
}
