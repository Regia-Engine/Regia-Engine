// SPDX-License-Identifier: MPL-2.0
//! Signed content manifests (ADR-2710, spec 40 § 11): a game that trusts Ed25519 keys checks the
//! detached `content-manifest.ron.sig` a host serves next to a manifest before it adopts the manifest.
//! Every failure keeps the running manifest, its chunk states and its sources. The host is the
//! loopback static server (`serve_dir_loopback`, plain `http://` to this machine), the same
//! harness as the content client tests; the `https://` transport is `content_https.rs`.

#![cfg(feature = "content-signing")]

use std::path::{Path, PathBuf};

use regia_asset::content::{
    CONTENT_MANIFEST_FILE, CONTENT_SIGNATURE_FILE, CONTENT_TRUST_FILE, ChunkEntry, ChunkState,
    ContentManager, ContentManifest, ContentSettings, ContentTrust, Delivery, HttpClient, HttpSource,
    RequestOptions, SignatureCheck, SignaturePolicy, SigningKey, hash_file, serve_dir_loopback,
};

const RUNNING: &str = "1.0-1-run";
const OFFERED: &str = "1.0-2-new";

struct Fixture {
    root: PathBuf,
    content: PathBuf,
    install: PathBuf,
    host: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = regia_test_utils::unique_temp_dir(tag);
        let fx = Self {
            content: root.join("content"),
            install: root.join("install"),
            host: root.join("host"),
            root,
        };
        for dir in [&fx.content, &fx.install, &fx.host.join(OFFERED)] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        std::fs::write(fx.content.join("base.fpak"), b"base pak").expect("base");
        fx
    }

    fn entry(dir: &Path, name: &str, delivery: Delivery) -> ChunkEntry {
        let file = format!("{name}.fpak");
        ChunkEntry {
            name: name.into(),
            size: std::fs::metadata(dir.join(&file)).expect("file").len(),
            hash: hash_file(&dir.join(&file)).expect("hash"),
            file,
            delivery,
            requires: Vec::new(),
            overrides: false,
            mount_order: 0,
            assets: 1,
            blocks: Vec::new(),
        }
    }

    /// The running manifest: base plus an `arena` chunk at version 1. It accepts [`OFFERED`].
    fn running(&self) -> ContentManifest {
        let served = self.host.join(RUNNING);
        std::fs::create_dir_all(&served).expect("mkdir");
        std::fs::write(served.join("arena.fpak"), b"arena v1").expect("arena");
        let mut m = ContentManifest::new(RUNNING, "linux");
        m.compatible_with.push(OFFERED.into());
        m.chunks
            .push(Self::entry(&self.content, "base", Delivery::Install));
        m.chunks.push(Self::entry(&served, "arena", Delivery::OnDemand));
        m
    }

    /// Publishes the offered build (arena at version 2) and returns the manifest bytes as served.
    fn publish(&self) -> Vec<u8> {
        let served = self.host.join(OFFERED);
        std::fs::write(served.join("arena.fpak"), b"arena v2, longer").expect("arena");
        let mut m = ContentManifest::new(OFFERED, "linux");
        m.compatible_with.push(RUNNING.into());
        m.chunks
            .push(Self::entry(&self.content, "base", Delivery::Install));
        m.chunks.push(Self::entry(&served, "arena", Delivery::OnDemand));
        m.write_to_dir(&served).expect("manifest");
        std::fs::write(self.host.join("latest.ron"), format!("\"{OFFERED}\"\n")).expect("latest");
        std::fs::read(served.join(CONTENT_MANIFEST_FILE)).expect("read back")
    }

    fn write_signature(&self, key: &SigningKey, manifest: &[u8]) {
        let sig = key.sign_manifest(manifest).to_ron_string().expect("ron");
        std::fs::write(self.host.join(OFFERED).join(CONTENT_SIGNATURE_FILE), sig).expect("sig");
    }

    fn manager(&self, trust: Option<ContentTrust>) -> ContentManager {
        let mut m = ContentManager::from_manifest(self.running(), &self.content, &self.install);
        m.set_trust(trust);
        m
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn key() -> SigningKey {
    SigningKey::generate().expect("keygen").0
}

fn trust(policy: SignaturePolicy, keys: &[&SigningKey]) -> Option<ContentTrust> {
    Some(ContentTrust::new(policy, keys.iter().map(|k| k.public_key()).collect()).expect("trust"))
}

/// The running manifest and every chunk state are what they were before a refused update.
fn assert_kept(manager: &ContentManager, before: &ContentManifest, states: &[(String, Option<ChunkState>)]) {
    assert_eq!(manager.manifest(), before, "the running manifest is kept");
    for (name, state) in states {
        assert_eq!(&manager.state(name), state, "{name} state is kept");
    }
}

fn states(m: &ContentManager) -> Vec<(String, Option<ChunkState>)> {
    ["base", "arena"]
        .iter()
        .map(|n| ((*n).to_owned(), m.state(n)))
        .collect()
}

#[test]
fn a_signed_manifest_round_trips_and_is_adopted() {
    let fx = Fixture::new("content-trust-roundtrip");
    let key = key();
    // The key file text reads back to the same key.
    let (again, text) = SigningKey::generate().expect("keygen");
    assert_eq!(
        SigningKey::from_key_file(&text).expect("reads").public_key(),
        again.public_key()
    );
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Required, &[&key]));
    manager.add_source(Box::new(HttpSource::new(&url, RUNNING).expect("source")));
    let update = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect("signed update");
    assert_eq!(manager.source_names(), vec!["http", "local"]);
    assert_eq!(
        update.signature,
        SignatureCheck::Verified { key_id: key.key_id() }
    );
    assert_eq!(
        (update.previous_build_id.as_str(), update.build_id.as_str()),
        (RUNNING, OFFERED)
    );
    assert_eq!(update.changed, vec!["arena".to_owned()]);
    assert_eq!(manager.manifest().build_id, OFFERED);
    // The http source now points at the new build's folder: the new arena file comes from there
    // and verifies against the adopted hash.
    let id = manager
        .request(&["arena"], RequestOptions::default())
        .expect("request");
    manager.advance(0, None);
    manager.wait_for_transfers();
    manager.advance(0, None);
    assert_eq!(
        manager.state("arena"),
        Some(ChunkState::Installed),
        "{:?}",
        manager.progress(id)
    );
    assert_eq!(
        std::fs::read(fx.install.join("arena.fpak")).expect("installed"),
        b"arena v2, longer"
    );
}

/// A verified manifest whose `sequence` is below the running one is refused. The running manifest
/// stays (ADR-14077). An equal sequence still adopts (`a_signed_manifest_round_trips_and_is_adopted`).
#[test]
fn an_older_signed_manifest_is_refused() {
    let fx = Fixture::new("content-trust-rollback");
    let key = key();
    let mut running = fx.running();
    running.sequence = 2;
    let served = fx.host.join(OFFERED);
    std::fs::write(served.join("arena.fpak"), b"arena older").expect("arena");
    let mut offered = ContentManifest::new(OFFERED, "linux");
    offered.sequence = 1;
    offered.compatible_with.push(RUNNING.into());
    offered
        .chunks
        .push(Fixture::entry(&fx.content, "base", Delivery::Install));
    offered
        .chunks
        .push(Fixture::entry(&served, "arena", Delivery::OnDemand));
    offered.write_to_dir(&served).expect("manifest");
    std::fs::write(fx.host.join("latest.ron"), format!("\"{OFFERED}\"\n")).expect("latest");
    let bytes = std::fs::read(served.join(CONTENT_MANIFEST_FILE)).expect("bytes");
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = ContentManager::from_manifest(running, &fx.content, &fx.install);
    manager.set_trust(trust(SignaturePolicy::Required, &[&key]));
    let before = manager.manifest().clone();
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("rollback");
    assert_eq!(err.reason(), "content_manifest_rollback", "{err}");
    assert_eq!(manager.manifest(), &before);
    assert!(!fx.install.join("content-manifest.adopted.ron").exists());
}

/// A signed `<chunk>.chunk.ron` from the host joins the manifest, and the next open keeps that
/// entry after checking the signature stored in the install directory.
#[test]
fn a_signed_dlc_entry_from_the_host_is_adopted_into_a_persisted_manifest() {
    let fx = Fixture::new("content-trust-dlc");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let bytes = b"hats";
    let served = fx.host.join(RUNNING);
    std::fs::create_dir_all(&served).expect("mkdir");
    std::fs::write(served.join("hats.fpak"), bytes).expect("pak");
    let entry = ChunkEntry {
        name: "hats".into(),
        file: "hats.fpak".into(),
        size: bytes.len() as u64,
        hash: hash_file(&served.join("hats.fpak")).expect("hash"),
        delivery: Delivery::External,
        requires: vec![format!("base@{RUNNING}")],
        overrides: false,
        mount_order: 1,
        assets: 1,
        blocks: Vec::new(),
    };
    let text = entry.to_ron_string().expect("entry ron");
    let entry_path = served.join("hats.chunk.ron");
    std::fs::write(&entry_path, &text).expect("entry");
    let sig = key
        .sign_chunk_entry(text.as_bytes())
        .to_ron_string()
        .expect("sig");
    std::fs::write(served.join("hats.chunk.ron.sig"), sig).expect("sig file");
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let settings = ContentSettings {
        content_dir: fx.content.clone(),
        install_dir: fx.install.clone(),
        max_concurrent: 1,
        step_budget: 1024,
        mount_installed_at_startup: false,
        background_verify: false,
        base_url: None,
    };
    let mut manager = ContentManager::open(&settings).expect("open");
    manager
        .adopt_signed_dlc_from_host(&HttpClient::new(), &url, "hats")
        .expect("adopt dlc");
    assert_eq!(
        manager.manifest().chunk("hats").map(|c| c.name.as_str()),
        Some("hats")
    );
    let again = ContentManager::open(&settings).expect("reopen");
    assert_eq!(
        again.manifest().chunk("hats").map(|c| c.file.as_str()),
        Some("hats.fpak")
    );
    assert_eq!(
        again.manifest().build_id,
        RUNNING,
        "the signed entry joins the packaged manifest it names as base"
    );
}

#[test]
fn a_tampered_manifest_is_refused_and_the_old_one_kept() {
    let fx = Fixture::new("content-trust-tampered-manifest");
    let key = key();
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    // The host (or a CDN in the middle) changes one chunk hash after signing.
    let mut text = String::from_utf8(bytes).expect("utf8");
    let arena = text.find("hash: \"").expect("a hash") + 7;
    let flipped = if &text[arena..=arena] == "0" { "1" } else { "0" };
    text.replace_range(arena..=arena, flipped);
    std::fs::write(fx.host.join(OFFERED).join(CONTENT_MANIFEST_FILE), text).expect("tamper");
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Required, &[&key]));
    let before = manager.manifest().clone();
    let before_states = states(&manager);
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("tampered");
    assert_eq!(err.reason(), "content_signature_invalid", "{err}");
    assert_kept(&manager, &before, &before_states);
}

#[test]
fn a_tampered_signature_is_refused_and_the_old_one_kept() {
    let fx = Fixture::new("content-trust-tampered-sig");
    let key = key();
    let bytes = fx.publish();
    let mut sig = key.sign_manifest(&bytes);
    let first = if sig.signature.starts_with('0') { "1" } else { "0" };
    sig.signature.replace_range(0..1, first);
    std::fs::write(
        fx.host.join(OFFERED).join(CONTENT_SIGNATURE_FILE),
        sig.to_ron_string().expect("ron"),
    )
    .expect("sig");
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Optional, &[&key]));
    let before = manager.manifest().clone();
    let before_states = states(&manager);
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("tampered signature");
    assert_eq!(err.reason(), "content_signature_invalid", "{err}");
    assert_kept(&manager, &before, &before_states);
    // Garbage in the signature file is the same error, never a panic or an adoption.
    std::fs::write(
        fx.host.join(OFFERED).join(CONTENT_SIGNATURE_FILE),
        b"\xff\x00 not ron",
    )
    .expect("junk");
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("junk signature");
    assert_eq!(err.reason(), "content_signature_invalid", "{err}");
    assert_kept(&manager, &before, &before_states);
}

#[test]
fn a_signature_by_an_untrusted_key_is_refused_and_rotation_accepts_the_next_key() {
    let fx = Fixture::new("content-trust-wrong-key");
    let (trusted, other) = (key(), key());
    let bytes = fx.publish();
    fx.write_signature(&other, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Required, &[&trusted]));
    let before = manager.manifest().clone();
    let before_states = states(&manager);
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("wrong key");
    assert_eq!(err.reason(), "content_signature_invalid", "{err}");
    assert!(err.to_string().contains(&other.key_id()), "{err}");
    assert_kept(&manager, &before, &before_states);
    // Rotation: the game trusts the old and the new key; the host signs with the new one.
    manager.set_trust(trust(SignaturePolicy::Required, &[&trusted, &other]));
    let update = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect("rotated key");
    assert_eq!(
        update.signature,
        SignatureCheck::Verified {
            key_id: other.key_id()
        }
    );
}

#[test]
fn a_missing_signature_follows_the_policy() {
    let fx = Fixture::new("content-trust-missing");
    let key = key();
    fx.publish();
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Required, &[&key]));
    let before = manager.manifest().clone();
    let before_states = states(&manager);
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("unsigned");
    assert_eq!(err.reason(), "content_signature_missing", "{err}");
    assert_kept(&manager, &before, &before_states);
    // Optional: an unsigned manifest is adopted and reported as such.
    manager.set_trust(trust(SignaturePolicy::Optional, &[&key]));
    let update = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect("optional");
    assert_eq!(update.signature, SignatureCheck::Unsigned);
    // A game that trusts no key keeps today's behaviour (TLS only).
    let mut plain = fx.manager(None);
    let update = plain
        .update_from_host(&HttpClient::new(), &url)
        .expect("not configured");
    assert_eq!(update.signature, SignatureCheck::NotConfigured);
}

#[test]
fn a_broken_trust_record_refuses_every_update() {
    let fx = Fixture::new("content-trust-broken-record");
    let key = key();
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    fx.running().write_to_dir(&fx.content).expect("packaged manifest");
    std::fs::write(
        fx.content.join(CONTENT_TRUST_FILE),
        "ContentTrust(format_version: 1, policy: Required, keys: [\"ed25519:00\"])",
    )
    .expect("broken");
    let mut settings = ContentSettings::for_content_dir(&fx.content);
    settings.install_dir = fx.install.clone();
    settings.background_verify = false;
    let mut manager = ContentManager::open(&settings).expect("opens");
    assert!(manager.trust_error().is_some());
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("fails closed");
    assert_eq!(err.reason(), "content_signature_invalid", "{err}");
    assert_eq!(manager.manifest().build_id, RUNNING);
    // A good record is read at open.
    ContentTrust::new(SignaturePolicy::Required, vec![key.public_key()])
        .expect("trust")
        .write_to_dir(&fx.content)
        .expect("write");
    let mut manager = ContentManager::open(&settings).expect("opens");
    assert_eq!(manager.trust().map(|t| t.key_ids()), Some(vec![key.key_id()]));
    manager
        .update_from_host(&HttpClient::new(), &url)
        .expect("verified");
    assert_eq!(manager.manifest().build_id, OFFERED);
}

#[test]
fn an_update_waits_for_chunks_in_flight() {
    let fx = Fixture::new("content-trust-in-flight");
    let bytes = fx.publish();
    let key = key();
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Required, &[&key]));
    manager
        .request(&["arena"], RequestOptions::default())
        .expect("request");
    let before = manager.manifest().clone();
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("in flight");
    assert_eq!(err.reason(), "chunk_in_use", "{err}");
    assert_eq!(manager.manifest(), &before);
}

/// The signature envelope is untrusted bytes from a host: no mutation of a real signature file
/// panics or hangs, and a signature check over a mutated file never verifies unless the mutation
/// left the record's fields unchanged (a reformatting). Same for the trust record.
#[test]
fn signature_and_trust_parsers_never_panic_on_mutations() {
    use regia_asset::content::{ContentSignature, check_manifest_signature};
    let key = key();
    let manifest =
        b"ContentManifest(format_version: 1, build_id: \"x\", platform: \"linux\", chunks: [])".to_vec();
    let good = key.sign_manifest(&manifest);
    let fixture = good.to_ron_string().expect("ron").into_bytes();
    let rejected = regia_test_utils::fuzz::fuzz_loader(&fixture, 0x2710, 3_000, ContentSignature::from_bytes);
    assert!(rejected > 0);
    // Every single-byte change of the record fails to parse or verify, or leaves the record's
    // fields unchanged.
    let trust = ContentTrust::new(SignaturePolicy::Required, vec![key.public_key()]).expect("trust");
    for i in 0..fixture.len() {
        for flip in [1u8, 0x20, 0x80] {
            let mut mutated = fixture.clone();
            mutated[i] ^= flip;
            match check_manifest_signature(Some(&trust), &manifest, Some(&mutated)) {
                Ok(_) => assert_eq!(
                    ContentSignature::from_bytes(&mutated).ok().as_ref(),
                    Some(&good),
                    "byte {i} flip {flip:#x} verified"
                ),
                Err(e) => assert_eq!(e.reason(), "content_signature_invalid", "byte {i}"),
            }
        }
    }
    let trust_fixture = ContentTrust::new(SignaturePolicy::Optional, vec![key.public_key()])
        .expect("trust")
        .to_ron_string()
        .expect("ron")
        .into_bytes();
    regia_test_utils::fuzz::fuzz_loader(&trust_fixture, 0x2712, 3_000, |b: &[u8]| {
        std::str::from_utf8(b)
            .map_err(|e| e.to_string())
            .and_then(|t| ContentTrust::from_ron_str(t).map_err(|e| e.to_string()))
    });
}

impl Fixture {
    fn settings(&self) -> ContentSettings {
        ContentSettings {
            content_dir: self.content.clone(),
            install_dir: self.install.clone(),
            max_concurrent: 1,
            step_budget: 1024,
            mount_installed_at_startup: false,
            background_verify: false,
            base_url: None,
        }
    }

    /// Writes the running manifest and the trust record the next `open` reads.
    fn install_packaged(&self, manifest: &ContentManifest, trust: &ContentTrust) {
        manifest.write_to_dir(&self.content).expect("packaged manifest");
        trust.write_to_dir(&self.content).expect("trust");
    }

    fn publish_sequence(&self, sequence: u64) -> Vec<u8> {
        let bytes = self.publish();
        let mut manifest = ContentManifest::from_ron_str(std::str::from_utf8(&bytes).expect("utf8"))
            .expect("offered manifest");
        manifest.sequence = sequence;
        manifest.write_to_dir(&self.host.join(OFFERED)).expect("rewrite");
        std::fs::read(self.host.join(OFFERED).join(CONTENT_MANIFEST_FILE)).expect("bytes")
    }
}

/// Replaces `dir` with a file so a later create/write of that path returns an IO error.
fn block_install(dir: &Path) {
    std::fs::remove_dir_all(dir).expect("clear install");
    std::fs::write(dir, b"not a directory").expect("block install");
}

fn flip_first_hash_digit(text: &str) -> String {
    let marker = "hash: \"";
    let at = text.find(marker).expect("a hash") + marker.len();
    let flipped = if text.as_bytes()[at] == b'0' { "1" } else { "0" };
    let mut out = text.to_owned();
    out.replace_range(at..=at, flipped);
    out
}

/// A parsed adopted file whose hash was edited, at the same or a higher sequence, must not be what
/// the next open runs. The packaged manifest stays.
#[test]
fn a_tampered_adopted_manifest_does_not_replace_the_packaged_one() {
    let fx = Fixture::new("content-trust-adopted-tamper");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let bytes = fx.publish_sequence(1);
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let settings = fx.settings();
    let mut manager = ContentManager::open(&settings).expect("open");
    manager.update_from_host(&HttpClient::new(), &url).expect("adopt");
    let adopted = fx.install.join("content-manifest.adopted.ron");
    let text = std::fs::read_to_string(&adopted).expect("adopted");
    let evil = flip_first_hash_digit(&text);
    assert_ne!(evil, text, "the tamper changes a hash digit");
    std::fs::write(&adopted, &evil).expect("tamper");
    let again = ContentManager::open(&settings).expect("reopen");
    assert_eq!(
        again.manifest().build_id,
        RUNNING,
        "the packaged manifest is kept"
    );
    // The edit flips the first `hash:` in the file, which is base's.
    let edited = ContentManifest::from_ron_str(&evil).expect("the edited file still parses");
    assert_ne!(
        again.manifest().chunk("base").map(|c| c.hash.as_str()),
        edited.chunk("base").map(|c| c.hash.as_str()),
        "the tampered base hash is not the one that runs"
    );
    assert_eq!(
        again.manifest().chunk("base").map(|c| c.hash.as_str()),
        running.chunk("base").map(|c| c.hash.as_str())
    );
}

/// A store patch that rewrites `content-manifest.ron` but leaves `sequence` unchanged is what the
/// next open runs. An adopted file at that same sequence must not hide it.
#[test]
fn a_store_patch_at_the_same_sequence_replaces_the_adopted_manifest() {
    let fx = Fixture::new("content-trust-store-patch");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let settings = fx.settings();
    let mut manager = ContentManager::open(&settings).expect("open");
    manager.update_from_host(&HttpClient::new(), &url).expect("adopt");
    assert_eq!(manager.manifest().build_id, OFFERED);
    std::fs::write(fx.content.join("arena.fpak"), b"store arena").expect("store pak");
    let mut patched = ContentManifest::new("1.0-3-store", "linux");
    // The store build accepts the adopted build id, so only the packaged-hash check can reject it.
    patched.compatible_with.push(OFFERED.into());
    patched
        .chunks
        .push(Fixture::entry(&fx.content, "base", Delivery::Install));
    patched
        .chunks
        .push(Fixture::entry(&fx.content, "arena", Delivery::OnDemand));
    patched.write_to_dir(&fx.content).expect("store manifest");
    let again = ContentManager::open(&settings).expect("reopen");
    assert_eq!(
        again.manifest().build_id,
        "1.0-3-store",
        "the packaged store patch is what runs"
    );
    assert_eq!(
        again.manifest().chunk("arena").map(|c| c.hash.as_str()),
        patched.chunk("arena").map(|c| c.hash.as_str())
    );
}

/// A `<chunk>.chunk.ron` beside the packaged manifest is still listed after an adopted manifest
/// wins the open.
#[test]
fn a_sidecar_dlc_entry_stays_when_the_adopted_manifest_wins() {
    let fx = Fixture::new("content-trust-sidecar");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let bonus = ChunkEntry {
        name: "bonus".into(),
        file: "bonus.fpak".into(),
        size: 1,
        hash: "ab".repeat(32),
        delivery: Delivery::External,
        requires: vec![format!("base@{RUNNING}")],
        overrides: false,
        mount_order: 2,
        assets: 1,
        blocks: Vec::new(),
    };
    std::fs::write(
        fx.content.join("bonus.chunk.ron"),
        bonus.to_ron_string().expect("bonus"),
    )
    .expect("sidecar");
    let bytes = fx.publish_sequence(1);
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let settings = fx.settings();
    let mut manager = ContentManager::open(&settings).expect("open");
    assert!(
        manager.manifest().chunk("bonus").is_some(),
        "open joins the sidecar first"
    );
    manager.update_from_host(&HttpClient::new(), &url).expect("adopt");
    let again = ContentManager::open(&settings).expect("reopen");
    assert_eq!(
        again.manifest().build_id,
        OFFERED,
        "the newer signed manifest wins"
    );
    assert_eq!(
        again.manifest().chunk("bonus").map(|c| c.file.as_str()),
        Some("bonus.fpak"),
        "the sidecar is applied to the manifest that won"
    );
}

/// A signed manifest for another platform, dropped into the install directory, does not run.
#[test]
fn an_adopted_manifest_for_another_platform_is_not_used() {
    let fx = Fixture::new("content-trust-adopted-platform");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let mut foreign = ContentManifest::new("9.0-1-win", "windows");
    foreign.sequence = 5;
    foreign
        .chunks
        .push(Fixture::entry(&fx.content, "base", Delivery::Install));
    let text = foreign.to_ron_string().expect("ron");
    let sig = key.sign_manifest(text.as_bytes()).to_ron_string().expect("sig");
    std::fs::write(fx.install.join("content-manifest.adopted.ron"), &text).expect("adopted");
    std::fs::write(fx.install.join("content-manifest.adopted.ron.sig"), sig).expect("sig");
    let again = ContentManager::open(&fx.settings()).expect("open");
    assert_eq!(again.manifest().platform, "linux");
    assert_eq!(again.manifest().build_id, RUNNING);
}

/// A signed manifest whose build id this package does not accept does not replace the packaged one.
#[test]
fn an_adopted_manifest_for_an_unaccepted_build_is_not_used() {
    let fx = Fixture::new("content-trust-adopted-base");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let mut foreign = ContentManifest::new("9.0-9-nope", "linux");
    foreign.sequence = 4;
    foreign
        .chunks
        .push(Fixture::entry(&fx.content, "base", Delivery::Install));
    let text = foreign.to_ron_string().expect("ron");
    let sig = key.sign_manifest(text.as_bytes()).to_ron_string().expect("sig");
    std::fs::write(fx.install.join("content-manifest.adopted.ron"), &text).expect("adopted");
    std::fs::write(fx.install.join("content-manifest.adopted.ron.sig"), sig).expect("sig");
    let again = ContentManager::open(&fx.settings()).expect("open");
    assert_eq!(again.manifest().build_id, RUNNING);
}

/// `update_from_host` leaves the running manifest, states and sources unchanged when the adopted
/// file cannot be written.
#[test]
fn an_unwritable_install_dir_leaves_the_running_manifest() {
    let fx = Fixture::new("content-trust-unwritable-update");
    let key = key();
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Required, &[&key]));
    manager.add_source(Box::new(HttpSource::new(&url, RUNNING).expect("source")));
    let before = manager.manifest().clone();
    let before_states = states(&manager);
    block_install(&fx.install);
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("unwritable");
    assert_eq!(err.reason(), "io", "{err}");
    assert_kept(&manager, &before, &before_states);
    assert_eq!(manager.source_names(), vec!["http", "local"]);
    // The http source still names the running build: the old arena file verifies.
    std::fs::remove_file(&fx.install).expect("unblock");
    std::fs::create_dir_all(&fx.install).expect("install");
    let id = manager
        .request(&["arena"], RequestOptions::default())
        .expect("request");
    manager.advance(0, None);
    manager.wait_for_transfers();
    manager.advance(0, None);
    assert_eq!(
        manager.state("arena"),
        Some(ChunkState::Installed),
        "{:?}",
        manager.progress(id)
    );
    assert_eq!(
        std::fs::read(fx.install.join("arena.fpak")).expect("installed"),
        b"arena v1"
    );
}

/// `adopt_signed_dlc_from_host` does not keep the new chunk when the adopted file cannot be written.
#[test]
fn an_unwritable_install_dir_does_not_keep_a_signed_dlc_entry() {
    let fx = Fixture::new("content-trust-unwritable-dlc");
    let key = key();
    let running = fx.running();
    running.write_to_dir(&fx.content).expect("packaged");
    let served = fx.host.join(RUNNING);
    std::fs::create_dir_all(&served).expect("mkdir");
    std::fs::write(served.join("hats.fpak"), b"hats").expect("pak");
    let entry = ChunkEntry {
        name: "hats".into(),
        file: "hats.fpak".into(),
        size: 4,
        hash: hash_file(&served.join("hats.fpak")).expect("hash"),
        delivery: Delivery::External,
        requires: vec![format!("base@{RUNNING}")],
        overrides: false,
        mount_order: 1,
        assets: 1,
        blocks: Vec::new(),
    };
    let text = entry.to_ron_string().expect("entry");
    std::fs::write(served.join("hats.chunk.ron"), &text).expect("entry");
    let sig = key
        .sign_chunk_entry(text.as_bytes())
        .to_ron_string()
        .expect("sig");
    std::fs::write(served.join("hats.chunk.ron.sig"), sig).expect("sig file");
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = ContentManager::open(&fx.settings()).expect("open");
    manager.set_trust(trust(SignaturePolicy::Required, &[&key]));
    let before = manager.manifest().clone();
    block_install(&fx.install);
    let err = manager
        .adopt_signed_dlc_from_host(&HttpClient::new(), &url, "hats")
        .expect_err("unwritable");
    assert_eq!(err.reason(), "io", "{err}");
    assert_eq!(manager.manifest(), &before);
    assert!(manager.manifest().chunk("hats").is_none());
}

/// The cook writes `sequence: 0`, so every real reopen compares 0 with 0: a signed adoption at the
/// same sequence over unchanged packaged bytes is what the next open runs.
#[test]
fn a_signed_adoption_at_sequence_zero_survives_a_reopen() {
    let fx = Fixture::new("content-trust-seq0-reopen");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    let offered = ContentManifest::from_ron_str(std::str::from_utf8(&bytes).expect("utf8")).expect("offered");
    assert_eq!((running.sequence, offered.sequence), (0, 0));
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let settings = fx.settings();
    let mut manager = ContentManager::open(&settings).expect("open");
    manager.update_from_host(&HttpClient::new(), &url).expect("adopt");
    let again = ContentManager::open(&settings).expect("reopen");
    assert_eq!(
        again.manifest().build_id,
        OFFERED,
        "the adopted manifest runs after a restart"
    );
    assert_eq!(
        again.manifest().chunk("arena").map(|c| c.hash.as_str()),
        offered.chunk("arena").map(|c| c.hash.as_str())
    );
}

/// With an optional signature policy, an unsigned update after a signed one removes the adopted
/// files, so the next open does not bring back the older signed manifest.
#[test]
fn an_unsigned_update_removes_the_adopted_files() {
    let fx = Fixture::new("content-trust-unsigned-clears");
    let key = key();
    let running = fx.running();
    let record = trust(SignaturePolicy::Optional, &[&key]).expect("trust");
    fx.install_packaged(&running, &record);
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let settings = fx.settings();
    let mut manager = ContentManager::open(&settings).expect("open");
    let first = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect("signed");
    assert!(
        matches!(first.signature, SignatureCheck::Verified { .. }),
        "{:?}",
        first.signature
    );
    let adopted = [
        "content-manifest.adopted.ron",
        "content-manifest.adopted.ron.sig",
        "content-manifest.adopted.packaged-hash",
    ];
    for name in adopted {
        assert!(
            fx.install.join(name).is_file(),
            "{name} is written by a verified update"
        );
    }
    // The host now serves an unsigned manifest for the same build at a later sequence.
    fx.publish_sequence(1);
    std::fs::remove_file(fx.host.join(OFFERED).join(CONTENT_SIGNATURE_FILE)).expect("drop sig");
    let second = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect("unsigned");
    assert_eq!(second.signature, SignatureCheck::Unsigned);
    assert_eq!(manager.manifest().sequence, 1);
    for name in adopted {
        assert!(
            !fx.install.join(name).exists(),
            "{name} is removed by an unverified update"
        );
    }
    let again = ContentManager::open(&settings).expect("reopen");
    assert_eq!(
        again.manifest().build_id,
        RUNNING,
        "the packaged manifest runs, not the older signed one"
    );
    assert_eq!(again.manifest().sequence, running.sequence);
}

/// A packaged manifest that exists but cannot be read fails the update: the hash of empty bytes
/// would match no manifest and silently drop the adoption at the next open.
#[test]
fn a_packaged_manifest_read_error_fails_the_update() {
    let fx = Fixture::new("content-trust-packaged-read-error");
    let key = key();
    let bytes = fx.publish();
    fx.write_signature(&key, &bytes);
    let (url, _) = serve_dir_loopback(fx.host.clone()).expect("server");
    let mut manager = fx.manager(trust(SignaturePolicy::Required, &[&key]));
    let before = manager.manifest().clone();
    let before_states = states(&manager);
    // A directory at the manifest path: reading it is an IO error other than not-found.
    std::fs::create_dir_all(fx.content.join(CONTENT_MANIFEST_FILE)).expect("block packaged");
    let err = manager
        .update_from_host(&HttpClient::new(), &url)
        .expect_err("packaged read error");
    assert_eq!(err.reason(), "io", "{err}");
    assert_kept(&manager, &before, &before_states);
    assert!(!fx.install.join("content-manifest.adopted.ron").exists());
}

/// An install-directory chunk entry larger than the hosted-manifest cap (16 MiB) is skipped before
/// it is read.
#[test]
fn an_oversized_install_chunk_entry_is_skipped_unread() {
    let fx = Fixture::new("content-trust-oversized-entry");
    let key = key();
    let record = trust(SignaturePolicy::Required, &[&key]).expect("trust");
    let entry = fx.install.join("hats.chunk.ron");
    let file = std::fs::File::create(&entry).expect("entry");
    file.set_len((16 << 20) + 1).expect("sparse entry");
    drop(file);
    std::fs::write(fx.install.join("hats.chunk.ron.sig"), b"not a signature").expect("sig");
    let mut manifest = fx.running();
    let skipped = manifest.add_signed_chunk_entries(&fx.install, Some(&record));
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert!(skipped[0].contains("larger than"), "{skipped:?}");
    assert!(manifest.chunk("hats").is_none());
}
