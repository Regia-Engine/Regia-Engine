// SPDX-License-Identifier: MPL-2.0
//! The editor's persisted per-user and per-project files as frozen formats (ADR-7902).
//!
//! The editor's own files (`editor_prefs.ron`, `editor_keymap.ron`, the layouts, the window state,
//! the Inspector pins, feature profiles, the project's view state and snap steps) outlive an editor
//! build like project content does, so `cargo xtask check-formats` guards their serde shapes and
//! `regia upgrade-project` reads their versions. Their types live in `regia_editor`, which is
//! desktop-only and never a dependency of `xtask` or `regia_cli`; this table is the bridge: one
//! descriptor per format with its version, migration sources and serde fingerprint.
//!
//! The table is checked against the real types by `regia_editor`'s
//! `user_formats::tests::the_core_descriptors_match_the_editor_types` (run it with
//! `REGIA_UPDATE_EDITOR_FORMATS=1` to rewrite the generated block below after a deliberate change:
//! then bump the version and add a migrator, and `cargo xtask check-formats --update`).

/// One editor file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorFormat {
    /// The registry name (`docs/formats/format-hashes.ron`, `regia upgrade-project`).
    pub name: &'static str,
    /// The file names (`/name`, a whole file name), suffixes (`.suffix`) and project-relative
    /// path patterns (`/.regia/collab/pins/*`) the format owns. See [`editor_file_owns`].
    pub files: &'static [&'static str],
    /// The current version.
    pub version: u32,
    /// The `from` versions of the registered migration steps.
    pub migration_sources: &'static [u32],
    /// The serde shape (`crate::schema::join_field_lists` of the root and every nested type).
    pub fingerprint: &'static str,
}

/// The descriptor named `name`.
#[must_use]
pub fn editor_format(name: &str) -> Option<&'static EditorFormat> {
    EDITOR_FORMATS.iter().find(|f| f.name == name)
}

// BEGIN GENERATED (regia_editor user_formats; REGIA_UPDATE_EDITOR_FORMATS=1)
/// Every editor file format.
pub const EDITOR_FORMATS: &[EditorFormat] = &[
    EditorFormat {
        name: "collab-session-log",
        files: &["/.regia/collab/sessions/*.jsonl"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,kind,epoch,project,level,seq,first,rows;seq,author,method,affected,outcome,undo_of",
    },
    EditorFormat {
        name: "editor-keymap",
        files: &["/editor_keymap.ron"],
        version: 2,
        migration_sources: &[1],
        fingerprint: "format_version,bindings,mouse",
    },
    EditorFormat {
        name: "editor-layout",
        files: &["/editor_layout.ron", ".editor_layout.ron"],
        version: 5,
        migration_sources: &[1, 2, 3, 4],
        fingerprint: "format_version,root,known_panels,floating,instances,closed_tabs,grid,motion_db,pinned_inspectors;tabs,active,rect;filter,folder,columns,locked;Tabs,Split;0:{tabs,active},1:{axis,fraction,first,second};Horizontal,Vertical;panel,tab_index,was_active,before,after,collapsed;Split,Floating;0:{axis,first,fraction,sibling_tabs},1:{rect};plane,major_every;open,path,rect;id,rect,os_window,open",
    },
    EditorFormat {
        name: "editor-panel",
        files: &[".editorpanel.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,title,layout,driver,size;Logic,Lua",
    },
    EditorFormat {
        name: "editor-prefs",
        files: &["/editor_prefs.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,values;Bool,Int,Float,Text;0:newtype,1:newtype,2:newtype,3:newtype",
    },
    EditorFormat {
        name: "editor-profile",
        files: &["/editor_profile.ron", ".editor_profile.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,name,hidden_areas,hidden_panels,hidden_kinds;3d,2d,animation,ui,networking,terrain,procgen,audio,scripting",
    },
    EditorFormat {
        name: "editor-theme",
        files: &[".editor_theme.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,name,tokens",
    },
    EditorFormat {
        name: "editor-view-state",
        files: &["/editor_view.ron"],
        version: 2,
        migration_sources: &[1],
        fingerprint: "format_version,recent_levels,levels,ui_designer;camera,bookmarks,locked,hidden,isolated,locked_layers,guides_2d,layout,active_pane,panes;target,distance,yaw,pitch,speed,fov_deg;kind,camera,view_mode,quality,show;size,safe_area,theme",
    },
    EditorFormat {
        name: "editor-window-state",
        files: &["/editor_window_state.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,projects,order;monitor,position,size,fullscreen,maximized,level,asset_tabs",
    },
    EditorFormat {
        name: "history-markers",
        files: &["/markers.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,version,markers;id,name,note,utc_unix_ms,undo_entry,author,versions;kind,client,session,turn,participant;user,agent,collaborator,tool",
    },
    EditorFormat {
        name: "inspector-pins",
        files: &["/inspector_pins.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,pins",
    },
    EditorFormat {
        name: "macro",
        files: &[".macro.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,name,parameters,steps;command,args;name,step,arg,default",
    },
    EditorFormat {
        name: "project-lock",
        files: &[".project-lock.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,user,host,pid",
    },
    EditorFormat {
        name: "project-save",
        files: &[".project-save.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,revision,files",
    },
    EditorFormat {
        name: "project-undo",
        files: &[".project-undo.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,revision,before,manifest_digest",
    },
    EditorFormat {
        name: "render-layers",
        files: &["/render_layers.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,layers;bit,name",
    },
    EditorFormat {
        name: "saved-searches",
        files: &["/saved_searches.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,searches,favorites;name,query,providers",
    },
    EditorFormat {
        name: "viewport-snap",
        files: &["/viewport_snap.ron"],
        version: 1,
        migration_sources: &[],
        fingerprint: "format_version,distance,angle_deg,scale",
    },
];
// END GENERATED

/// Whether registry pattern `pattern` owns the project-relative path `relative`.
///
/// `/name` (one slash) is a whole file name. A `/` pattern that contains another `/` is a
/// project-relative path: `*` is one non-empty path segment, and `*.ext` is one segment that
/// ends in `.ext` and is longer than that suffix. `~suffix` is a file-name suffix that ignores
/// ASCII case. Any other pattern is a file-name suffix. A `\` in `relative` is treated as `/`.
#[must_use]
pub fn editor_file_owns(pattern: &str, relative: &str) -> bool {
    let normalized = relative.replace('\\', "/");
    let relative = normalized.trim_start_matches("./");
    let file_name = relative.rsplit('/').next().unwrap_or(relative);
    if let Some(rest) = pattern.strip_prefix('/') {
        if let Some((dir, leaf)) = rest.rsplit_once('/') {
            let Some((rel_dir, rel_leaf)) = relative.rsplit_once('/') else {
                return false;
            };
            return rel_dir == dir && segment_matches(leaf, rel_leaf);
        }
        return file_name == rest;
    }
    if let Some(any_case) = pattern.strip_prefix('~') {
        let (name, suffix) = (file_name.as_bytes(), any_case.as_bytes());
        return name.len() >= suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix);
    }
    file_name.ends_with(pattern)
}

/// `pattern` against one path segment. `*` is any non-empty segment; `*.ext` requires a longer
/// stem so a file named only `.ext` does not match.
fn segment_matches(pattern: &str, segment: &str) -> bool {
    if segment.is_empty() || segment.contains('/') {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix('*') {
        return !suffix.is_empty() && segment.len() > suffix.len() && segment.ends_with(suffix);
    }
    pattern == segment
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_sorted_and_files_are_names_or_suffixes() {
        let names: Vec<&str> = EDITOR_FORMATS.iter().map(|f| f.name).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted, "sorted by name, no repeats");
        for f in EDITOR_FORMATS {
            assert!(f.version >= 1, "{}", f.name);
            assert!(!f.files.is_empty(), "{}", f.name);
            assert!(
                f.files.iter().all(|p| p.starts_with('/') || p.starts_with('.')),
                "{}: {:?}",
                f.name,
                f.files
            );
            assert!(
                f.migration_sources.iter().all(|v| *v < f.version),
                "{}: a migration source at or above the current version",
                f.name
            );
            assert!(!f.fingerprint.is_empty(), "{}", f.name);
        }
        assert_eq!(editor_format("inspector-pins").map(|f| f.version), Some(1));
        assert!(editor_format("nope").is_none());
    }

    #[test]
    fn collab_session_log_owns_its_directory_only() {
        let log = editor_format("collab-session-log").expect("log").files[0];
        assert!(editor_file_owns(log, ".regia/collab/sessions/3.jsonl"));
        assert!(!editor_file_owns(log, ".regia/collab/sessions/.jsonl"));
        assert!(!editor_file_owns(log, "events.jsonl"));
        assert!(!editor_file_owns(log, ".regia/agent/audit.jsonl"));
        assert!(editor_file_owns("/net.ron", "net.ron"));
        assert!(!editor_file_owns("/net.ron", "cabinet.ron"));
        assert!(editor_file_owns("/server.key", ".regia/collab/server.key"));
    }
}
