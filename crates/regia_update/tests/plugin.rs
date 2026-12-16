// SPDX-License-Identifier: MPL-2.0
//! `UpdatePlugin` inside an app: the check is opt-in, never blocks a frame, and its answer (or its failure) lands
//! in the `Updates` resource with the install's mode, journal and rolled-back version.
#![cfg(feature = "test-support")]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use regia_update::install::InstallLayout;
use regia_update::sign::{PlatformFile, SigningKey, manifest_text, sign_manifest};
use regia_update::{
    Artifact, Checker, DEFAULT_CONTEXT, Decision, FetchError, Http, ManifestError, ReleaseSource, Trust,
    UpdatePlugin, UpdateSettings, Updates, platform_key,
};
use semver::Version;

fn layout() -> InstallLayout {
    InstallLayout::new("Partner Game", "partner-game-launch", "partner-game")
}

fn write(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).unwrap_or_else(|err| panic!("{err}"));
    }
    fs::write(path, text).unwrap_or_else(|err| panic!("{err}"));
}

/// A complete release folder of version 0.2.0, removed on drop.
struct Folder {
    dir: PathBuf,
    root: PathBuf,
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn folder(label: &str) -> Folder {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("regia-update-plugin-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let root = dir.join("partner-game");
    let suffix = std::env::consts::EXE_SUFFIX;
    write(&root.join("VERSION"), "v0.2.0\n");
    write(&root.join(format!("partner-game-launch{suffix}")), "launcher");
    write(&root.join("bin").join(format!("partner-game{suffix}")), "game");
    Folder { dir, root }
}

fn key() -> SigningKey {
    SigningKey::from_seed(&[9u8; 32]).unwrap_or_else(|err| panic!("{err}"))
}

/// A signed envelope offering `version` for this platform.
fn envelope(signer: &SigningKey, version: &str) -> Vec<u8> {
    let platform = platform_key();
    let url = format!("https://downloads.partner-game.invalid/{version}.tar.gz");
    let file = PlatformFile {
        platform: &platform,
        url: &url,
        size: 16,
        sha256: [7u8; 32],
    };
    let text = manifest_text(version, 1, "0.0.1", false, "", &[file]);
    sign_manifest(signer, DEFAULT_CONTEXT, &text).into_bytes()
}

/// A release source that answers only after the test opens its gate, so a frame can run while the check is out.
struct Gated {
    gate: Mutex<mpsc::Receiver<()>>,
    envelope: Vec<u8>,
}

impl ReleaseSource for Gated {
    fn manifest(&self, _http: &Http) -> Result<Option<Vec<u8>>, FetchError> {
        let gate = self.gate.lock().map_err(|_| FetchError::Offline("gate".into()))?;
        // An error means the test ended (its sender dropped): answer anyway, nobody is listening.
        let _ = gate.recv();
        Ok(Some(self.envelope.clone()))
    }

    fn artifact_url(&self, artifact: &Artifact) -> String {
        artifact.url.clone()
    }
}

fn settings(root: &Path, source: Arc<dyn ReleaseSource>, check_on_start: bool) -> UpdateSettings {
    UpdateSettings {
        source,
        trust: Trust::from_key_texts(&[&key().public_key_text()], DEFAULT_CONTEXT)
            .unwrap_or_else(|err| panic!("{err}")),
        checker: Checker::new(Duration::from_secs(120)).thread_name("partner-game-update"),
        layout: layout(),
        root: root.to_path_buf(),
        current: Version::new(0, 2, 0),
        launcher: Version::new(0, 2, 0),
        check_on_start,
    }
}

fn gated(envelope: Vec<u8>) -> (Arc<Gated>, mpsc::Sender<()>) {
    let (open, gate) = mpsc::channel();
    (
        Arc::new(Gated {
            gate: Mutex::new(gate),
            envelope,
        }),
        open,
    )
}

fn updates(app: &regia_app::App) -> &Updates {
    app.world()
        .get_resource::<Updates>()
        .unwrap_or_else(|| panic!("UpdatePlugin inserts Updates"))
}

#[test]
fn the_check_never_blocks_a_frame_and_records_the_decision() {
    let folder = folder("frame");
    let (source, open) = gated(envelope(&key(), "0.3.0"));
    let mut app = regia_app::App::new();
    app.add_plugins(UpdatePlugin::new(settings(&folder.root, source, true)));

    // The source is still holding its answer: these frames return, with the check out.
    for _ in 0..3 {
        app.update();
    }
    assert!(updates(&app).checking());
    assert_eq!(updates(&app).checks(), 1);
    assert_eq!(updates(&app).decision(), None);
    assert_eq!(updates(&app).status_json()["decision"], serde_json::Value::Null);
    assert_eq!(updates(&app).status_json()["checking"], true);

    open.send(()).unwrap_or_else(|err| panic!("{err}"));
    // Polls until the answer lands; the deadline only bounds a broken check thread.
    let give_up = Instant::now() + Duration::from_secs(120);
    while updates(&app).checking() {
        assert!(Instant::now() < give_up, "the check never finished");
        app.update();
        std::thread::yield_now();
    }
    match updates(&app).decision() {
        Some(Decision::Install(version, artifact)) => {
            assert_eq!(*version, Version::new(0, 3, 0));
            assert_eq!(artifact.size, 16);
        }
        other => panic!("expected an install offer, got {other:?}"),
    }
    let status = updates(&app).status_json();
    assert_eq!(status["mode"], "apply");
    assert_eq!(status["mode_text"], serde_json::Value::Null);
    assert_eq!(status["current"], "0.2.0");
    assert_eq!(status["platform"], platform_key());
    assert_eq!(status["decision"], "install");
    assert_eq!(status["offered"], "0.3.0");
    assert_eq!(status["error"], serde_json::Value::Null);
    assert_eq!(status["checking"], false);
    assert_eq!(status["checks"], 1);
    assert_eq!(status["journal_phase"], serde_json::Value::Null);
    assert_eq!(status["bad_version"], serde_json::Value::Null);
}

#[test]
fn nothing_is_checked_until_the_game_asks_and_one_check_runs_at_a_time() {
    let folder = folder("opt-in");
    let (source, open) = gated(envelope(&key(), "0.3.0"));
    let mut app = regia_app::App::new();
    app.add_plugins(UpdatePlugin::new(settings(&folder.root, source, false)));
    for _ in 0..3 {
        app.update();
    }
    assert!(!updates(&app).checking());
    assert_eq!(updates(&app).checks(), 0);

    let mut resource = app
        .world_mut()
        .get_resource_mut::<Updates>()
        .unwrap_or_else(|| panic!("Updates"));
    assert!(resource.start_check());
    assert!(
        !resource.start_check(),
        "a second check while one runs is refused"
    );
    assert_eq!(resource.checks(), 1);
    drop(open);
}

#[test]
fn a_wrong_key_or_a_failed_check_leaves_no_decision_and_one_sentence() {
    let folder = folder("errors");
    let (source, _open) = gated(Vec::new());
    let none = |_: &str| -> Option<OsString> { None };
    let mut updates = Updates::new(settings(&folder.root, source, false), &none);

    updates.finish(Ok(Some(envelope(
        &SigningKey::from_seed(&[1u8; 32]).unwrap_or_else(|err| panic!("{err}")),
        "0.3.0",
    ))));
    assert_eq!(updates.decision(), None);
    let error = updates
        .error()
        .unwrap_or_else(|| panic!("a refused manifest is an error"));
    assert_eq!(error, ManifestError::BadSignature.to_string());
    assert!(!error.contains('\n'), "{error}");

    updates.finish(Err(FetchError::TimedOut));
    assert_eq!(updates.decision(), None);
    assert_eq!(updates.error(), Some(FetchError::TimedOut.to_string().as_str()));

    updates.finish(Ok(None));
    assert_eq!(updates.decision(), Some(&Decision::UpToDate));
    assert_eq!(updates.error(), None);

    updates.finish(Ok(Some(envelope(&key(), "0.1.0"))));
    assert_eq!(updates.decision(), Some(&Decision::UpToDate));
    assert_eq!(updates.status_json()["decision"], "up_to_date");
}

#[test]
fn a_managed_install_reports_check_only_with_the_sentence() {
    let folder = folder("managed");
    let (source, _open) = gated(Vec::new());
    let flatpak =
        |name: &str| -> Option<OsString> { (name == "FLATPAK_ID").then(|| "game.partner.Game".into()) };
    let updates = Updates::new(settings(&folder.root, source, false), &flatpak);
    let status = updates.status_json();
    assert_eq!(status["mode"], "check_only");
    let text = status["mode_text"].as_str().unwrap_or_else(|| panic!("{status}"));
    assert!(text.contains("Partner Game"), "{text}");
}
