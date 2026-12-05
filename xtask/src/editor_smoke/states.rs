// SPDX-License-Identifier: MPL-2.0
//! The Content panel's states a default panel shot never shows (owed rows PO-328, PO-331, PO-332;
//! ADR-10939): the folder pane's "Engine content (read-only)" section, the "Reading asset details…"
//! note while the index's worker reads `.meta` facts, and the status bar's "Asset jobs: N" while an
//! import runs. Each step brings the state up through the agent protocol, waits for it on agent
//! state (never a sleep), checks the text is in the window's accessibility tree, screenshots, and
//! checks the state still held after the screenshot, so the picture is of that state.
//!
//! The details note lasts only while the worker reads; the step holds it open with a named pipe as
//! the `.meta` of a new asset (`assets/smoke-state-reading/hold.txt.meta`): the worker's read waits
//! on the pipe until the step removes it. Unix only (`mkfifo`); elsewhere the step is a SKIP.

use std::path::Path;

use serde_json::{Value, json};

use super::{Body, Driver};

/// The step names (`panel:<name>`; `--only 'panel:content*'` selects them with the panel's own step).
pub const ENGINE_STEP: &str = "content+engine_folder";
/// See [`ENGINE_STEP`].
pub const READING_STEP: &str = "content+reading_details";
/// See [`ENGINE_STEP`].
pub const JOBS_STEP: &str = "content+asset_jobs";

/// The folder pane's engine root, as `content_index::engine_root_pane` labels it.
pub const ENGINE_ROOT_TEXT: &str = "Engine content (read-only)";
/// The Content panel's note while the facts worker reads (`content.rs`, `ed-content-reading-asset-details`).
pub const READING_TEXT: &str = "Reading asset details…";
/// The status bar indicator's prefix (`shell_status.rs`, `ed-shell-status-asset-jobs`).
pub const JOBS_TEXT: &str = "Asset jobs: ";

/// The engine folder the engine step opens (a built-in folder: `engine://net/profiles`).
const ENGINE_FOLDER_NAME: &str = "profiles";
const ENGINE_FOLDER: &str = "engine://net/profiles";

/// How many frames a wait for an agent-visible state may take.
const STATE_FRAMES: u32 = 600;

/// The side of the generated import source (a noise PNG, so the import's cook runs long enough
/// for a screenshot of the running job).
pub const JOB_TEXTURE_SIDE: u32 = 4096;

/// The names of the accessibility tree's nodes (`editor.a11y_tree`), in tree order.
pub fn a11y_names(reply: &Value) -> Vec<String> {
    reply
        .get("nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|node| node.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// The `{ running, queued }` asset-job counts of an `editor.asset_jobs` reply.
pub fn active_jobs(reply: &Value) -> u64 {
    let counts = reply.get("counts");
    let n = |key: &str| {
        counts
            .and_then(|c| c.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    n("running") + n("queued")
}

/// The state of job `id` in an `editor.asset_jobs` reply.
pub fn job_state(reply: &Value, id: &str) -> Option<String> {
    reply
        .get("jobs")
        .and_then(Value::as_array)?
        .iter()
        .find(|job| job.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|job| job.get("state").and_then(Value::as_str))
        .map(str::to_owned)
}

/// A noise image of `side` × `side` RGB pixels (xorshift, fixed seed: the same bytes every run).
pub fn noise_png(path: &Path, side: u32) -> Result<(), String> {
    let mut state: u32 = 0x9e37_79b9;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let img = image::RgbImage::from_fn(side, side, |_, _| {
        let v = next().to_le_bytes();
        image::Rgb([v[0], v[1], v[2]])
    });
    let pending = path.with_extension("png.tmp");
    img.save_with_format(&pending, image::ImageFormat::Png)
        .map_err(|e| format!("writing {}: {e}", pending.display()))?;
    std::fs::rename(&pending, path).map_err(|e| format!("publishing {}: {e}", path.display()))
}

/// The pipe that holds the facts worker: removed (path first, then the last open end, so every
/// reader gets end-of-file and a later open finds no file) when dropped, on every exit path.
#[cfg(unix)]
struct HeldMeta {
    path: std::path::PathBuf,
    pipe: Option<std::fs::File>,
}

#[cfg(unix)]
impl HeldMeta {
    /// Makes `path` a named pipe and opens it read-write (on Linux and macOS that open does not
    /// wait for a reader, and while it is open a reader's own open does not wait either: only its
    /// read waits, for bytes or the end of the file).
    fn create(path: &Path) -> Result<Self, String> {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .map_err(|e| format!("mkfifo: {e}"))?;
        if !status.success() {
            return Err(format!("mkfifo {} failed: {status}", path.display()));
        }
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("opening the pipe {}: {e}", path.display()));
        match pipe {
            Ok(pipe) => Ok(Self {
                path: path.to_path_buf(),
                pipe: Some(pipe),
            }),
            Err(e) => {
                let _ = std::fs::remove_file(path);
                Err(e)
            }
        }
    }

    fn release(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        self.pipe = None;
    }
}

#[cfg(unix)]
impl Drop for HeldMeta {
    fn drop(&mut self) {
        self.release();
    }
}

impl Driver {
    /// The three state steps, after the panel pass.
    pub(super) fn state_steps(&mut self) {
        self.step("panel", ENGINE_STEP, "panels", |d| d.engine_folder_body());
        self.step("panel", READING_STEP, "panels", |d| d.reading_details_body());
        self.step("panel", JOBS_STEP, "panels", |d| d.asset_jobs_body());
    }

    /// Opens the Content panel and turns the accessibility tree on (the text checks read it).
    fn open_content(&mut self, body: &mut Body) -> bool {
        if let Err(e) = self.call("editor.layout_apply", json!({ "open": "content" })) {
            body.outcome = super::report::Outcome::Fail;
            body.note(format!("editor.layout_apply {{ open: content }} failed: {e}"));
            return false;
        }
        let _ = self.call("editor.a11y_keep_tree", json!({ "on": true }));
        if let Err(e) = self.wait_frames(2) {
            body.outcome = super::report::Outcome::Fail;
            body.note(e);
            return false;
        }
        true
    }

    /// Back to the built-in layout with the accessibility tree off.
    fn close_content(&mut self) {
        let _ = self.call("editor.a11y_keep_tree", json!({ "on": false }));
        self.reset_layout();
        let _ = self.wait_frames(1);
    }

    /// Whether the accessibility tree has a node whose name passes `wanted` (two frames are drawn
    /// first, so the tree is the current one); the matching names.
    fn drawn_text(&mut self, wanted: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
        self.wait_frames(2)?;
        let tree = self
            .call("editor.a11y_tree", json!({}))
            .map_err(|e| format!("editor.a11y_tree failed: {e}"))?;
        Ok(a11y_names(&tree).into_iter().filter(|n| wanted(n)).collect())
    }

    /// Polls `probe` once per drawn frame until it answers `Some`, at most [`STATE_FRAMES`] frames.
    fn wait_state<T>(&mut self, mut probe: impl FnMut(&mut Self) -> Option<T>) -> Option<T> {
        for _ in 0..STATE_FRAMES {
            if let Some(found) = probe(self) {
                return Some(found);
            }
            if self.wait_frames(1).is_err() {
                return None;
            }
        }
        None
    }

    fn engine_folder_body(&mut self) -> Body {
        let mut body = Body::pass();
        body.call = Some(json!({ "method": "editor.content_filter", "params": { "engine": true } }));
        if !self.open_content(&mut body) {
            return body;
        }
        match self.call("editor.content_filter", json!({ "engine": true })) {
            Ok(reply) if reply.get("engine").and_then(Value::as_bool) == Some(true) => {
                let folders = reply.get("engine_folders").cloned().unwrap_or(Value::Null);
                if !folders.to_string().contains(ENGINE_FOLDER) {
                    body.outcome = super::report::Outcome::Fail;
                    body.note(format!("engine_folders has no {ENGINE_FOLDER}: {folders}"));
                }
            }
            Ok(reply) => {
                body.outcome = super::report::Outcome::Fail;
                body.note(format!(
                    "editor.content_filter {{ engine: true }} did not turn the chip on: {reply}"
                ));
            }
            Err(e) => {
                body.outcome = super::report::Outcome::Fail;
                body.note(format!("editor.content_filter {{ engine: true }} failed: {e}"));
            }
        }
        match self.drawn_text(|n| n == ENGINE_ROOT_TEXT) {
            Ok(found) if !found.is_empty() => body.note(format!("drawn: \"{ENGINE_ROOT_TEXT}\"")),
            Ok(_) => {
                body.outcome = super::report::Outcome::Fail;
                body.note(format!("the folder pane does not show \"{ENGINE_ROOT_TEXT}\""));
            }
            Err(e) => {
                body.outcome = super::report::Outcome::Fail;
                body.note(e);
            }
        }
        // Open an engine folder as a click on its row does (the agent's folder param takes project
        // folders only): the list then shows the engine files.
        match self.call(
            "editor.a11y_action",
            json!({ "name": ENGINE_FOLDER_NAME, "action": "click" }),
        ) {
            Ok(_) => {
                let shown = self.wait_state(|d| {
                    let view = d.call("editor.content_view", json!({})).ok()?;
                    let folder = view.get("folder").and_then(Value::as_str)?.trim_end_matches('/').to_owned();
                    (folder == ENGINE_FOLDER).then_some(folder)
                });
                match shown {
                    Some(folder) => body.note(format!("the list shows {folder}")),
                    None => {
                        body.outcome = super::report::Outcome::Fail;
                        body.note(format!(
                            "a click on the \"{ENGINE_FOLDER_NAME}\" row did not show {ENGINE_FOLDER} (editor.content_view folder)"
                        ));
                    }
                }
            }
            Err(e) => body.note(format!(
                "the engine folder was not opened (editor.a11y_action refused: {e}); the shot shows the root section"
            )),
        }
        let _ = self.wait_frames(2);
        self.attach_screenshot_region(&format!("panel:{ENGINE_STEP}"), Some("content"), &mut body);
        let _ = self.call("editor.content_filter", json!({ "engine": false }));
        let _ = self.call("editor.content_view", json!({ "folder": "assets" }));
        self.close_content();
        body
    }

    /// The index's `facts_pending` (`editor.content_index` with no search: it reads no facts).
    #[cfg(unix)]
    fn facts_pending(&mut self) -> Option<bool> {
        self.call("editor.content_index", json!({}))
            .ok()?
            .get("facts_pending")
            .and_then(Value::as_bool)
    }

    #[cfg(not(unix))]
    fn reading_details_body(&mut self) -> Body {
        Body::skip("holds the facts worker with a named pipe (mkfifo): Unix hosts only")
    }

    #[cfg(unix)]
    fn reading_details_body(&mut self) -> Body {
        let mut body = Body::pass();
        body.call = Some(json!({ "method": "editor.content_filter", "params": { "states": ["review"] } }));
        if !self.open_content(&mut body) {
            return body;
        }
        // A state chip needs the `.meta` facts: this call reads them for every asset there is now,
        // so the worker the panel starts later has only the held asset to read.
        if let Err(e) = self.call("editor.content_filter", json!({ "states": ["review"] })) {
            self.close_content();
            return Body::fail(format!(
                "editor.content_filter {{ states: [review] }} failed: {e}"
            ));
        }
        if self.wait_state(|d| d.facts_pending().filter(|p| !p)).is_none() {
            let _ = self.call("editor.content_filter", json!({ "clear": true }));
            self.close_content();
            return Body::fail("the index's facts worker never went idle before the held asset was added");
        }
        let folder = self.spec.project.join("assets/smoke-state-reading");
        let mut held = match std::fs::create_dir_all(&folder)
            .map_err(|e| format!("creating {}: {e}", folder.display()))
            .and_then(|()| HeldMeta::create(&folder.join("hold.txt.meta")))
        {
            Ok(held) => held,
            Err(e) => {
                let _ = self.call("editor.content_filter", json!({ "clear": true }));
                self.close_content();
                return Body::fail(e);
            }
        };
        let asset = folder.join("hold.txt");
        if let Err(e) = std::fs::write(&asset, b"editor-smoke: an asset whose .meta the step holds\n") {
            held.release();
            let _ = self.call("editor.content_filter", json!({ "clear": true }));
            self.close_content();
            return Body::fail(format!("writing {}: {e}", asset.display()));
        }
        // The index lists the new folder; the panel's next view starts the worker on its `.meta`.
        let _ = self.call("editor.content_index", json!({ "refresh": true }));
        if self.wait_state(|d| d.facts_pending().filter(|p| *p)).is_none() {
            body.outcome = super::report::Outcome::Fail;
            body.note("the panel never started the facts worker for the held asset (editor.content_index facts_pending)");
        } else {
            match self.drawn_text(|n| n == READING_TEXT) {
                Ok(found) if !found.is_empty() => body.note(format!("drawn: \"{READING_TEXT}\"")),
                Ok(_) => {
                    body.outcome = super::report::Outcome::Fail;
                    body.note(format!(
                        "facts_pending is true but the panel does not show \"{READING_TEXT}\""
                    ));
                }
                Err(e) => {
                    body.outcome = super::report::Outcome::Fail;
                    body.note(e);
                }
            }
            self.attach_screenshot_region(&format!("panel:{READING_STEP}"), Some("content"), &mut body);
            if self.facts_pending() != Some(true) {
                body.outcome = super::report::Outcome::Fail;
                body.note("the worker finished before the screenshot was taken");
            }
        }
        held.release();
        if self.wait_state(|d| d.facts_pending().filter(|p| !p)).is_none() {
            body.outcome = super::report::Outcome::Fail;
            body.note("the facts worker did not finish after the pipe was removed");
        } else {
            body.note("released: the worker finished");
        }
        let _ = std::fs::remove_dir_all(&folder);
        let _ = self.call("editor.content_filter", json!({ "clear": true }));
        let _ = self.call("editor.content_index", json!({ "refresh": true }));
        self.close_content();
        body
    }

    fn asset_jobs_body(&mut self) -> Body {
        let mut body = Body::pass();
        let source_dir = self.spec.work.join("smoke-state");
        let source = source_dir.join("smoke-noise.png");
        if let Err(e) = std::fs::create_dir_all(&source_dir)
            .map_err(|e| format!("creating {}: {e}", source_dir.display()))
            .and_then(|()| noise_png(&source, JOB_TEXTURE_SIDE))
        {
            return Body::fail(e);
        }
        let params = json!({
            "sources": [source.display().to_string()],
            "folder": "smoke-state-jobs",
            "async": true,
        });
        body.call = Some(json!({ "method": "editor.import", "params": params }));
        if !self.open_content(&mut body) {
            return body;
        }
        let job = match self.call("editor.import", params) {
            Ok(reply) => match reply.get("job").and_then(Value::as_str) {
                Some(job) => job.to_owned(),
                None => {
                    self.close_content();
                    return Body::fail(format!(
                        "editor.import {{ async: true }} answered no job: {reply}"
                    ));
                }
            },
            Err(e) => {
                self.close_content();
                return Body::fail(format!("editor.import {{ async: true }} failed: {e}"));
            }
        };
        let running = |d: &mut Self| -> Option<String> {
            let reply = d.call("editor.asset_jobs", json!({})).ok()?;
            let state = job_state(&reply, &job)?;
            (matches!(state.as_str(), "running" | "queued") && active_jobs(&reply) > 0).then_some(state)
        };
        if running(self).is_none() {
            body.outcome = super::report::Outcome::Fail;
            body.note(format!(
                "{job} was not running right after editor.import answered"
            ));
        } else {
            match self.drawn_text(|n| n.starts_with(JOBS_TEXT)) {
                Ok(found) if !found.is_empty() => body.note(format!("drawn: \"{}\" ({job})", found[0])),
                Ok(_) => {
                    body.outcome = super::report::Outcome::Fail;
                    body.note(format!("{job} runs but the status bar shows no \"{JOBS_TEXT}N\""));
                }
                Err(e) => {
                    body.outcome = super::report::Outcome::Fail;
                    body.note(e);
                }
            }
            // The whole window: the indicator is in the status bar, under the dock.
            self.attach_screenshot(&format!("panel:{JOBS_STEP}"), &mut body);
            match running(self) {
                Some(state) => body.note(format!("{job} still {state} after the screenshot")),
                None => {
                    body.outcome = super::report::Outcome::Fail;
                    body.note(format!(
                        "{job} ended before the screenshot was taken (a {JOB_TEXTURE_SIDE}² import cooked too fast)"
                    ));
                }
            }
        }
        // The import ends (done or failed) before the next step.
        let ended = self.wait_state(|d| {
            let reply = d.call("editor.asset_jobs", json!({})).ok()?;
            job_state(&reply, &job).filter(|s| !matches!(s.as_str(), "running" | "queued"))
        });
        match ended.as_deref() {
            Some("done") => body.note(format!("{job} done")),
            Some(other) => {
                body.outcome = super::report::Outcome::Fail;
                body.note(format!("{job} ended {other}"));
            }
            None => {
                body.outcome = super::report::Outcome::Fail;
                body.note(format!("{job} did not end within {STATE_FRAMES} frames"));
            }
        }
        let _ = std::fs::remove_dir_all(&source_dir);
        self.close_content();
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_step_names_fall_under_the_content_panel_glob() {
        for name in [ENGINE_STEP, READING_STEP, JOBS_STEP] {
            let key = format!("panel:{name}");
            assert!(
                super::super::inventory::selected(&key, &["panel:content*".to_owned()], &[]),
                "{key}"
            );
            assert!(
                !super::super::inventory::selected(&key, &["panel:viewport".to_owned()], &[]),
                "{key}"
            );
        }
    }

    #[test]
    fn job_replies_read_state_and_active_count() {
        let reply = json!({
            "jobs": [{ "id": "import:1", "state": "running" }, { "id": "thumbnails", "state": "queued" }],
            "counts": { "queued": 1, "running": 1, "done": 0, "failed": 0, "active": 2 }
        });
        assert_eq!(job_state(&reply, "import:1").as_deref(), Some("running"));
        assert_eq!(job_state(&reply, "import:9"), None);
        assert_eq!(active_jobs(&reply), 2);
        assert_eq!(active_jobs(&json!({})), 0);
    }

    #[test]
    fn a11y_names_list_every_named_node() {
        let tree = json!({ "nodes": [{ "name": "Asset jobs: 1" }, { "role": "Pane" }, { "name": "Reading asset details…" }] });
        assert_eq!(a11y_names(&tree), ["Asset jobs: 1", "Reading asset details…"]);
    }

    #[test]
    fn the_noise_source_is_a_png_of_the_asked_size_and_the_same_every_time() {
        let dir = regia_test_utils::unique_temp_dir("editor-smoke-noise");
        let (a, b) = (dir.join("a.png"), dir.join("b.png"));
        noise_png(&a, 64).expect("a");
        noise_png(&b, 64).expect("b");
        let img = image::open(&a).expect("decodes");
        assert_eq!((img.width(), img.height()), (64, 64));
        assert_eq!(std::fs::read(&a).expect("a"), std::fs::read(&b).expect("b"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_held_meta_blocks_a_reader_until_released_and_leaves_no_file() {
        let dir = regia_test_utils::unique_temp_dir("editor-smoke-held");
        let path = dir.join("hold.txt.meta");
        let mut held = HeldMeta::create(&path).expect("pipe");
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let (read_tx, read) = std::sync::mpsc::channel();
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            use std::io::Read;
            // The held pipe has a writer, so the open does not wait; the read does.
            let mut file = std::fs::File::open(&reader_path)?;
            let _ = opened_tx.send(());
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let _ = read_tx.send(());
            Ok::<_, std::io::Error>(bytes)
        });
        opened.recv().expect("the reader opened the pipe");
        assert!(read.try_recv().is_err(), "the read waits while the pipe is held");
        held.release();
        let bytes = reader.join().expect("reader").expect("end of file, not an error");
        assert!(bytes.is_empty());
        assert!(!path.exists(), "the release removes the pipe");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
