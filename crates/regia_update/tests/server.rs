// SPDX-License-Identifier: MPL-2.0
//! The dedicated server's start flow against a loopback release host: install, fresh restart, confirm, rollback
//! after a failed fresh start, the remembered bad version, halts and refusals.
#![cfg(feature = "test-support")]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use regia_update::install::{Install, InstallLayout};
use regia_update::server::{Next, Start, at_start, confirm_later, install_root};
use regia_update::sign::{PlatformFile, SigningKey, manifest_text, sign_manifest};
use regia_update::test_server::TestServer;
use regia_update::{Checker, DEFAULT_CONTEXT, Http, StaticUrl, Trust, digest, platform_key};
use semver::Version;

const FRESH: &str = "PARTNER_GAME_SERVER_UPDATED";

fn layout() -> InstallLayout {
    InstallLayout::new("Partner Game", "partner-game-launch", "partner-game")
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn v(text: &str) -> Version {
    regia_update::manifest::parse_version(text).unwrap_or_else(|| panic!("{text}"))
}

struct World {
    dir: PathBuf,
    root: PathBuf,
    server: TestServer,
    key: SigningKey,
    http: Http,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn write(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).unwrap_or_else(|err| panic!("{err}"));
    }
    fs::write(path, text).unwrap_or_else(|err| panic!("{err}"));
}

fn tar_gz(entries: &[(String, String)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    for (name, text) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o755);
        header.set_mtime(0);
        builder
            .append_data(&mut header, name, text.as_bytes())
            .unwrap_or_else(|err| panic!("{err}"));
    }
    let gz = builder.into_inner().unwrap_or_else(|err| panic!("{err}"));
    gz.finish().unwrap_or_else(|err| panic!("{err}"))
}

impl World {
    fn new(label: &str, installed: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("regia-update-server-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("partner-game");
        write(&root.join("VERSION"), &format!("v{installed}\n"));
        write(&root.join(exe("partner-game-launch")), "launcher");
        write(&root.join("bin").join(exe("partner-game")), "game");
        write(
            &root.join("bin").join(exe("partner-game-server")),
            &format!("server {installed}"),
        );
        Self {
            dir,
            root,
            server: TestServer::start().unwrap_or_else(|err| panic!("{err}")),
            key: SigningKey::from_seed(&[5u8; 32]).unwrap_or_else(|err| panic!("{err}")),
            http: Checker::new(Duration::from_secs(30)).http(),
        }
    }

    fn publish_full(&self, version: &str, with_server: bool, halt: bool, message: &str) {
        let top = format!("partner-game-v{version}");
        let mut entries = vec![
            (format!("{top}/VERSION"), format!("v{version}\n")),
            (
                format!("{top}/{}", exe("partner-game-launch")),
                "launcher".to_owned(),
            ),
            (format!("{top}/bin/{}", exe("partner-game")), "game".to_owned()),
        ];
        if with_server {
            entries.push((
                format!("{top}/bin/{}", exe("partner-game-server")),
                format!("server {version}"),
            ));
        }
        let archive = tar_gz(&entries);
        let path = format!("/partner-game-v{version}.tar.gz");
        let platform = platform_key();
        let url = self.server.url(&path);
        let file = PlatformFile {
            platform: &platform,
            url: &url,
            size: archive.len() as u64,
            sha256: digest::sha256(&archive),
        };
        self.server.put(&path, archive);
        let text = manifest_text(version, 1, "0.0.1", halt, message, &[file]);
        let envelope = sign_manifest(&self.key, DEFAULT_CONTEXT, &text);
        self.server.put("/stable.json", envelope.into_bytes());
    }

    fn publish(&self, version: &str) {
        self.publish_full(version, true, false, "");
    }

    /// One start of the server at `current`; `fresh` sets the fresh-start variable.
    fn start(&self, current: &str, fresh: bool) -> (Next, Vec<String>) {
        self.start_seeing(current, fresh, &mut |_| {})
    }

    /// `World::start`, passing each line to `seen` as it is said.
    fn start_seeing(&self, current: &str, fresh: bool, seen: &mut dyn FnMut(&str)) -> (Next, Vec<String>) {
        let source = StaticUrl::new(&self.server.url("/stable.json")).unwrap_or_else(|err| panic!("{err}"));
        let trust = Trust::from_key_texts(&[&self.key.public_key_text()], DEFAULT_CONTEXT)
            .unwrap_or_else(|err| panic!("{err}"));
        let layout = layout();
        let current = v(current);
        let env = move |name: &str| (fresh && name == FRESH).then(|| OsString::from("1"));
        let start = Start {
            http: &self.http,
            source: &source,
            trust: &trust,
            layout: &layout,
            server: "partner-game-server",
            current: &current,
            root: &self.root,
            fresh_env: FRESH,
            env: &env,
        };
        let mut lines = Vec::new();
        let next = at_start(&start, &mut |line: &str, _detail: Option<&str>| {
            seen(line);
            lines.push(line.to_owned());
        });
        for line in &lines {
            assert!(
                line.ends_with('.') && !line.contains(". ") && !line.contains('\n'),
                "one sentence: {line:?}"
            );
            assert!(line.contains("Partner Game"), "names the game: {line:?}");
        }
        (next, lines)
    }

    fn running(&self) -> String {
        fs::read_to_string(self.root.join("bin").join(exe("partner-game-server"))).unwrap_or_default()
    }

    fn install(&self) -> Install {
        Install::new(&self.root, &layout())
    }
}

/// A second server started from the same install waits while another start holds the update lock, and says so
/// once. No sleeps: the waiting line tells the holder to let go.
#[test]
fn a_second_server_waits_for_the_first_one_s_update() {
    let w = World::new("lock", "0.1.0");
    w.publish("0.2.0");
    let held = w
        .install()
        .lock(&mut || panic!("nobody else holds it"))
        .unwrap_or_else(|| panic!("held"));
    let (said_tx, said_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        // Lets go once the start said that it waits; a start that never waits closes the channel instead.
        let waited = said_rx.recv().is_ok();
        drop(held);
        waited
    });
    let (next, lines) = w.start_seeing("0.1.0", false, &mut move |line| {
        if line.contains("waits for it to finish") {
            let _ = said_tx.send(());
        }
    });
    assert!(
        holder.join().unwrap_or(false),
        "the start waited for the lock: {lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("waits for it to finish"))
            .count(),
        1,
        "{lines:?}"
    );
    assert_eq!(next, Next::Restart { fresh: true }, "{lines:?}");
    assert_eq!(w.running(), "server 0.2.0");
}

#[test]
fn the_install_root_is_the_folder_with_the_version_file() {
    let w = World::new("root", "0.1.0");
    let l = layout();
    assert_eq!(
        install_root(&w.root.join("bin").join(exe("partner-game-server")), &l),
        Some(w.root.clone())
    );
    assert_eq!(
        install_root(&w.root.join(exe("partner-game-server")), &l),
        Some(w.root.clone())
    );
    assert_eq!(
        install_root(&w.dir.join("elsewhere/partner-game-server"), &l),
        None
    );
}

#[test]
fn a_newer_release_installs_restarts_fresh_and_is_confirmed() {
    let w = World::new("install", "0.1.0");
    assert_eq!(
        w.start("0.1.0", false),
        (Next::Serve, vec![]),
        "nothing published"
    );
    w.publish("0.2.0");
    let (next, lines) = w.start("0.1.0", false);
    assert_eq!(next, Next::Restart { fresh: true }, "{lines:?}");
    assert!(
        lines.last().is_some_and(|l| l.contains("updated to 0.2.0")),
        "{lines:?}"
    );
    assert_eq!(w.running(), "server 0.2.0");
    // The fresh start serves on probation, then the timer keeps the update.
    assert_eq!(w.start("0.2.0", true).0, Next::ServeOnProbation);
    confirm_later(&w.root, &layout(), Duration::ZERO)
        .unwrap_or_else(|err| panic!("{err}"))
        .join()
        .unwrap_or_else(|_| panic!("confirm thread"));
    assert!(w.install().journal().is_none(), "confirmed");
    assert_eq!(
        w.start("0.2.0", false),
        (Next::Serve, vec![]),
        "up to date, not installed twice"
    );
    assert_eq!(w.running(), "server 0.2.0");
}

#[test]
fn a_failed_fresh_start_rolls_back_and_the_version_is_not_installed_again() {
    let w = World::new("rollback", "0.1.0");
    w.publish("0.2.0");
    assert_eq!(w.start("0.1.0", false).0, Next::Restart { fresh: true });
    assert_eq!(w.start("0.2.0", true).0, Next::ServeOnProbation);
    // The fresh server stopped before the confirm: the supervisor starts it without the variable.
    let (next, lines) = w.start("0.2.0", false);
    assert_eq!(next, Next::Restart { fresh: false });
    assert!(lines[0].contains("0.2.0 stopped before it was up"), "{lines:?}");
    assert_eq!(w.running(), "server 0.1.0");
    assert_eq!(w.install().bad_version(), Some(v("0.2.0")));
    let (next, lines) = w.start("0.1.0", false);
    assert_eq!(next, Next::Serve);
    assert!(lines[0].contains("0.2.0 did not start here before"), "{lines:?}");
    assert_eq!(w.running(), "server 0.1.0");
}

#[test]
fn halted_managed_or_serverless_releases_are_not_installed() {
    let w = World::new("refused", "0.1.0");
    w.publish_full("0.2.0", true, true, "a save bug");
    let (next, lines) = w.start("0.1.0", false);
    assert_eq!(next, Next::Serve);
    assert!(lines[0].contains("paused updates"), "{lines:?}");
    let requests = w.server.requests();
    assert!(
        requests.iter().all(|r| r.starts_with("GET /stable.json ")),
        "no archive: {requests:?}"
    );

    w.publish_full("0.2.0", false, false, "");
    let (next, lines) = w.start("0.1.0", false);
    assert_eq!(next, Next::Serve);
    assert!(lines.iter().any(|l| l.contains("no server program")), "{lines:?}");
    assert_eq!(w.running(), "server 0.1.0");

    w.publish("0.2.0");
    write(&w.root.join("UPDATES-MANAGED"), "");
    let (next, lines) = w.start("0.1.0", false);
    assert_eq!(next, Next::Serve);
    assert!(lines[0].contains("Another program manages updates"), "{lines:?}");
    assert_eq!(w.running(), "server 0.1.0");
}

#[test]
fn a_swap_cut_off_is_put_back_at_the_next_start() {
    let w = World::new("cut", "0.1.0");
    w.publish("0.2.0");
    assert_eq!(w.start("0.1.0", false).0, Next::Restart { fresh: true });
    // Rewrite the journal as a swap that never finished: the next start undoes it.
    let journal = w.root.join(".update/journal.json");
    let text = fs::read_to_string(&journal)
        .unwrap_or_default()
        .replace("probation", "swapping");
    fs::write(&journal, text).unwrap_or_else(|err| panic!("{err}"));
    let (_, lines) = w.start("0.2.0", false);
    assert!(lines[0].contains("was cut off"), "{lines:?}");
    assert_eq!(w.running(), "server 0.1.0");
}
