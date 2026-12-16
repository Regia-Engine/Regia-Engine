// SPDX-License-Identifier: MPL-2.0
//! The network half of self-update against a loopback server: resumable, hash-checked downloads, web-page and
//! redirect handling, the credential's origin rule, GitHub release picking and the bounded check thread.
#![cfg(feature = "test-support")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use regia_update::fetch::{CheckHandle, Checker, Credential, FetchError, ReleaseSource, StaticUrl};
use regia_update::test_server::{Behaviour, TestServer};
use regia_update::{Artifact, digest};

/// A body that is not one byte repeated, so a resume at the wrong offset changes the hash.
fn body(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        })
        .collect()
}

fn server() -> TestServer {
    TestServer::start().expect("loopback test server")
}

fn artifact(server: &TestServer, path: &str, bytes: &[u8]) -> Artifact {
    Artifact {
        url: server.url(path),
        size: bytes.len() as u64,
        sha256: digest::sha256(bytes),
    }
}

/// A fresh empty folder under the target's temporary space.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("regia-update-fetch-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn part_of(dir: &Path, artifact: &Artifact) -> PathBuf {
    dir.join(format!(
        "{}.archive.part",
        regia_update::hex::encode(&artifact.sha256)
    ))
}

fn final_of(dir: &Path, artifact: &Artifact) -> PathBuf {
    dir.join(format!("{}.archive", regia_update::hex::encode(&artifact.sha256)))
}

fn download(dir: &Path, artifact: &Artifact) -> Result<PathBuf, FetchError> {
    let source = StaticUrl::new(&artifact.url).expect("url");
    Checker::new(Duration::from_secs(30))
        .http()
        .download(&source, artifact, dir, &mut |_, _| true)
}

/// Polls until the check reports. The loop ends because the check either answers or passes its budget.
fn wait(handle: &mut CheckHandle) -> Result<Option<Vec<u8>>, FetchError> {
    loop {
        if let Some(result) = handle.poll() {
            return result;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_cut_download_resumes_from_its_partial_file() {
    let server = server();
    let bytes = body(200_000);
    server.put("/game-linux.tar.gz", bytes.clone());
    let artifact = artifact(&server, "/game-linux.tar.gz", &bytes);
    let dir = scratch("resume");
    server.set(Behaviour {
        cut_next_at: Some(70_000),
        ..Behaviour::default()
    });
    let cut = download(&dir, &artifact);
    assert!(matches!(cut, Err(FetchError::Offline(_))), "{cut:?}");
    let kept = std::fs::metadata(part_of(&dir, &artifact))
        .expect("the partial file is kept")
        .len();
    assert!(kept > 0 && kept < bytes.len() as u64, "{kept}");
    assert!(!final_of(&dir, &artifact).exists());

    let done = download(&dir, &artifact).expect("resumed download");
    assert_eq!(done, final_of(&dir, &artifact));
    assert_eq!(std::fs::read(&done).expect("final file"), bytes);
    assert!(!part_of(&dir, &artifact).exists());
    let requests = server.requests();
    assert_eq!(
        requests.last().map(String::as_str),
        Some(format!("GET /game-linux.tar.gz auth=no range={kept}").as_str()),
        "{requests:?}"
    );
    // A file already in place is reused without a request.
    let before = server.requests().len();
    assert_eq!(download(&dir, &artifact), Ok(done));
    assert_eq!(server.requests().len(), before);
}

#[test]
fn a_200_answer_to_a_range_request_restarts_from_zero() {
    let server = server();
    let bytes = body(50_000);
    server.put("/game.zip", bytes.clone());
    server.set(Behaviour {
        ignore_range: true,
        ..Behaviour::default()
    });
    let artifact = artifact(&server, "/game.zip", &bytes);
    let dir = scratch("restart");
    // Wrong bytes in the partial file: appending the whole body after them would fail the hash.
    std::fs::write(part_of(&dir, &artifact), vec![0xee; 1000]).expect("partial file");
    let done = download(&dir, &artifact).expect("restarted download");
    assert_eq!(std::fs::read(done).expect("final file"), bytes);
    assert_eq!(
        server.requests(),
        vec!["GET /game.zip auth=no range=1000".to_owned()]
    );
}

#[test]
fn a_web_page_is_refused_and_the_partial_file_is_untouched() {
    let server = server();
    let bytes = body(30_000);
    server.put("/game.zip", bytes.clone());
    let artifact = artifact(&server, "/game.zip", &bytes);
    let dir = scratch("portal");
    let part = part_of(&dir, &artifact);
    std::fs::write(&part, &bytes[..1000]).expect("partial file");
    server.set(Behaviour {
        answer_all: Some((
            "text/html; charset=utf-8".into(),
            b"<html>sign in</html>".to_vec(),
        )),
        ..Behaviour::default()
    });
    assert_eq!(download(&dir, &artifact), Err(FetchError::WebPage));
    assert_eq!(std::fs::read(&part).expect("partial file kept"), &bytes[..1000]);
    assert!(!final_of(&dir, &artifact).exists());
    // A manifest request behind the same portal is refused too.
    let http = Checker::new(Duration::from_secs(30)).http();
    let manifest = StaticUrl::new(&server.url("/update.json")).expect("url");
    assert_eq!(manifest.manifest(&http), Err(FetchError::WebPage));
}

#[test]
fn a_hash_mismatch_leaves_no_final_file() {
    let server = server();
    let bytes = body(40_000);
    server.put("/game.zip", bytes.clone());
    let mut artifact = artifact(&server, "/game.zip", &bytes);
    artifact.sha256 = digest::sha256(b"another archive");
    let dir = scratch("hash");
    assert_eq!(download(&dir, &artifact), Err(FetchError::Hash));
    assert!(!final_of(&dir, &artifact).exists());
    assert!(!part_of(&dir, &artifact).exists());
    // The wrong size is refused before any byte is kept.
    let mut short = artifact.clone();
    short.sha256 = digest::sha256(&bytes);
    short.size = 10;
    assert_eq!(download(&dir, &short), Err(FetchError::Size));
    assert!(!final_of(&dir, &short).exists() && !part_of(&dir, &short).exists());
}

#[test]
fn the_credential_stays_on_its_origin() {
    let api = server();
    let storage = server();
    let token = format!("{}{}", "partner_game_", "token_0123456789");
    let credential = Credential::bearer(&api.url(""), &token).expect("credential");
    assert!(!format!("{credential:?}").contains(&token));
    let refused = Credential::bearer(&api.url(""), "bad token with spaces").expect_err("refused");
    assert!(!format!("{refused:?} {refused}").contains("spaces"));

    storage.put("/blob", b"stored".to_vec());
    api.redirect("/asset", &storage.url("/blob"));
    let http = Checker::new(Duration::from_secs(30)).http();
    let got = http.get_small(&api.url("/asset"), &[], Some(&credential), 1024);
    assert_eq!(got, Ok(Some(b"stored".to_vec())));
    assert_eq!(api.requests(), vec!["GET /asset auth=yes range=-".to_owned()]);
    assert_eq!(storage.requests(), vec!["GET /blob auth=no range=-".to_owned()]);
    // A request that starts on another origin never carries it.
    let direct = http.get_small(&storage.url("/blob"), &[], Some(&credential), 1024);
    assert_eq!(direct, Ok(Some(b"stored".to_vec())));
    assert_eq!(
        storage.requests().last().map(String::as_str),
        Some("GET /blob auth=no range=-")
    );
}

#[test]
fn a_check_reports_the_envelope_or_nothing_published() {
    let server = server();
    server.put("/update.json", b"{\"signed\":\"x\"}".to_vec());
    let checker = Checker::new(Duration::from_secs(60)).user_agent("partner-game-launcher/1.0");
    let found: Arc<dyn ReleaseSource> = Arc::new(StaticUrl::new(&server.url("/update.json")).expect("url"));
    let mut handle = checker.check(found);
    assert_eq!(wait(&mut handle), Ok(Some(b"{\"signed\":\"x\"}".to_vec())));
    assert_eq!(handle.poll(), None, "the result is reported once");
    let missing: Arc<dyn ReleaseSource> = Arc::new(StaticUrl::new(&server.url("/none.json")).expect("url"));
    assert_eq!(wait(&mut checker.check(missing)), Ok(None));
}

/// The host accepts the connection and never answers. With a zero budget the first poll is past the deadline
/// while the thread is still waiting for headers, so the check is abandoned; with a small budget the polls end
/// the same way, because no answer can arrive.
#[test]
fn a_check_past_its_budget_is_abandoned() {
    let server = server();
    server.set(Behaviour {
        never_answer: true,
        ..Behaviour::default()
    });
    let source: Arc<dyn ReleaseSource> = Arc::new(StaticUrl::new(&server.url("/update.json")).expect("url"));
    let mut handle = Checker::new(Duration::ZERO).check(Arc::clone(&source));
    assert_eq!(handle.poll(), Some(Err(FetchError::TimedOut)));
    assert_eq!(handle.poll(), None);
    let mut handle = Checker::new(Duration::from_millis(50))
        .thread_name("partner-game-update")
        .check(source);
    assert_eq!(wait(&mut handle), Err(FetchError::TimedOut));
}

#[test]
fn player_messages_name_no_host() {
    let server = server();
    for err in [
        FetchError::Offline(server.url("/x")),
        FetchError::Status(404),
        FetchError::Status(500),
        FetchError::WebPage,
        FetchError::Hash,
        FetchError::Disk("disk full".into()),
        FetchError::TimedOut,
    ] {
        let text = err.to_string();
        assert!(!text.contains("127.0.0.1") && !text.contains("http"), "{text}");
        assert!(text.ends_with('.'), "{text}");
    }
}

#[cfg(feature = "github")]
mod github {
    use super::*;
    use regia_update::GitHubReleases;

    const REPO: &str = "partner-game/partner-game";
    const ASSET: &str = "partner-game-update.json";
    const TOKEN: &str = "partner_game_test_token_0123";

    /// A recorded release list page (newest first), with `{API}` for the server's base URL: a draft with a
    /// manifest, a release without one, then the release the source must pick.
    const PAGE: &str = r#"[
      {"url": "{API}/repos/partner-game/partner-game/releases/30", "tag_name": "v0.9.0-rc.1", "draft": true,
       "prerelease": true, "assets": [
         {"url": "{API}/repos/partner-game/partner-game/releases/assets/30", "name": "partner-game-update.json",
          "content_type": "application/json", "size": 15}]},
      {"url": "{API}/repos/partner-game/partner-game/releases/21", "tag_name": "v0.8.1", "draft": false,
       "prerelease": false, "assets": [
         {"url": "{API}/repos/partner-game/partner-game/releases/assets/21", "name": "notes.txt",
          "content_type": "text/plain", "size": 4}]},
      {"url": "{API}/repos/partner-game/partner-game/releases/10", "tag_name": "v0.8.0", "draft": false,
       "prerelease": false, "assets": [
         {"url": "{API}/repos/partner-game/partner-game/releases/assets/10", "name": "partner-game-update.json",
          "content_type": "application/json", "size": 15},
         {"url": "{API}/repos/partner-game/partner-game/releases/assets/11",
          "name": "partner-game-v0.8.0-linux-x86_64.tar.gz", "content_type": "application/gzip", "size": 9000}]}
    ]"#;

    fn list_path() -> String {
        format!("/repos/{REPO}/releases?per_page=20")
    }

    #[test]
    fn the_newest_non_draft_release_with_the_manifest_is_picked() {
        let api = server();
        let storage = server();
        api.set(Behaviour {
            require_token: Some(TOKEN.into()),
            ..Behaviour::default()
        });
        api.put_typed(
            &list_path(),
            "application/json",
            PAGE.replace("{API}", &api.url("")).into_bytes(),
        );
        api.redirect(
            &format!("/repos/{REPO}/releases/assets/10"),
            &storage.url("/m.json"),
        );
        storage.put("/m.json", b"{\"signed\":\"x\"}".to_vec());
        let archive = body(9000);
        api.redirect(
            &format!("/repos/{REPO}/releases/assets/11"),
            &storage.url("/a.tar.gz"),
        );
        storage.put("/a.tar.gz", archive.clone());

        let credential = Credential::bearer(&api.url(""), TOKEN).expect("credential");
        let source =
            Arc::new(GitHubReleases::new(&api.url(""), REPO, ASSET, Some(credential)).expect("source"));
        let checker = Checker::new(Duration::from_secs(60));
        let as_source: Arc<dyn ReleaseSource> = source.clone();
        assert_eq!(
            wait(&mut checker.check(as_source)),
            Ok(Some(b"{\"signed\":\"x\"}".to_vec()))
        );
        assert_eq!(source.release_tag().as_deref(), Some("v0.8.0"));

        // The manifest names the public download URL; the source downloads the API asset of the same name.
        let artifact = Artifact {
            url: "https://downloads.example.test/partner-game/v0.8.0/partner-game-v0.8.0-linux-x86_64.tar.gz"
                .into(),
            size: archive.len() as u64,
            sha256: digest::sha256(&archive),
        };
        assert_eq!(
            source.artifact_url(&artifact),
            api.url(&format!("/repos/{REPO}/releases/assets/11"))
        );
        let dir = scratch("github");
        let done = checker
            .http()
            .download(source.as_ref(), &artifact, &dir, &mut |_, _| true)
            .expect("download through the API");
        assert_eq!(std::fs::read(done).expect("final file"), archive);

        let api_log = api.requests();
        assert!(
            api_log.iter().all(|line| line.contains("auth=yes")),
            "{api_log:?}"
        );
        assert_eq!(api_log[0], format!("GET {} auth=yes range=-", list_path()));
        let storage_log = storage.requests();
        assert_eq!(storage_log.len(), 2, "{storage_log:?}");
        assert!(
            storage_log.iter().all(|line| line.contains("auth=no")),
            "{storage_log:?}"
        );
    }

    #[test]
    fn no_access_is_an_error_and_an_empty_list_is_nothing_published() {
        let api = server();
        api.set(Behaviour {
            require_token: Some("someone-elses-token".into()),
            ..Behaviour::default()
        });
        api.put(&list_path(), b"[]".to_vec());
        let http = Checker::new(Duration::from_secs(60)).http();
        let source = GitHubReleases::new(&api.url(""), REPO, ASSET, None).expect("source");
        assert_eq!(source.manifest(&http), Err(FetchError::Status(404)));
        api.set(Behaviour::default());
        assert_eq!(source.manifest(&http), Ok(None));
    }

    #[test]
    fn settings_are_checked_and_have_no_defaults() {
        let api = server();
        let base = api.url("");
        assert!(GitHubReleases::new(&base, "partner-game", ASSET, None).is_err());
        assert!(GitHubReleases::new(&base, "../partner-game", ASSET, None).is_err());
        assert!(GitHubReleases::new(&base, REPO, "a/b.json", None).is_err());
        assert!(GitHubReleases::new("ftp://example.test", REPO, ASSET, None).is_err());
        let elsewhere = Credential::bearer("https://other.example.test", TOKEN).expect("credential");
        assert!(GitHubReleases::new(&base, REPO, ASSET, Some(elsewhere)).is_err());
    }
}
