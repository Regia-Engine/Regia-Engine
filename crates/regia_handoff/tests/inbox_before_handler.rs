// SPDX-License-Identifier: MPL-2.0
//! A bundle that the OS stages before the game installed its handler. The handler is global to the
//! process, so this test has a process of its own.

use regia_handoff::platform::{drain_staging_inbox, install_open_url_handler, poll_inbound_events};
use regia_handoff::{
    BUNDLE_SCHEMA, BundleManifest, DEFAULT_CHUNK_SIZE, HandoffError, PlatformPackages, ReceiveEvent,
    file_sha256, write_regiabundle,
};

#[test]
fn a_bundle_opened_before_the_handler_exists_waits_for_it() -> Result<(), HandoffError> {
    let root = std::env::temp_dir().join(format!("regia-inbox-before-handler-{}", std::process::id()));
    let staging = root.join("Documents").join("Inbox");
    std::fs::create_dir_all(&staging)?;
    let payload = root.join("payload.bin");
    std::fs::write(&payload, b"opened early")?;
    let manifest = BundleManifest {
        schema: BUNDLE_SCHEMA.to_string(),
        game_id: "sample.game".to_string(),
        game_display_name: "Sample".to_string(),
        packages: PlatformPackages {
            android: String::new(),
            ios: "org.example.sample".to_string(),
            windows: String::new(),
            linux: String::new(),
            macos: String::new(),
        },
        name: "early.bin".to_string(),
        size: 12,
        sha256: file_sha256(&payload)?,
        chunk_size: DEFAULT_CHUNK_SIZE,
        kind: "save".to_string(),
        kind_version: 1,
        rules_id: "rules.1".to_string(),
        min_game_version: "1".to_string(),
    };
    let staged = staging.join("early.regiabundle");
    write_regiabundle(&manifest, &payload, &staged)?;

    let early = drain_staging_inbox(&staging);
    assert!(staged.is_file(), "the only copy of the bundle is gone: {early:?}");
    assert!(early.is_empty(), "{early:?}");
    assert!(poll_inbound_events().is_empty());

    let inbox = root.join("inbox");
    install_open_url_handler("sample.game".to_string(), inbox.clone(), None)?;
    let events = drain_staging_inbox(&staging);
    assert!(
        matches!(events.as_slice(), [ReceiveEvent::Verified { path, .. }] if *path == inbox.join("early.bin")),
        "{events:?}"
    );
    assert!(!staged.exists());
    std::fs::remove_dir_all(&root)?;
    Ok(())
}
