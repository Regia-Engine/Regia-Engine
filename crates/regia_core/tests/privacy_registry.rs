// SPDX-License-Identifier: MPL-2.0
//! The process-wide secret registry under contention and after a panic. One test per binary: it
//! holds the registry, which every other test in the same process would see.

use std::sync::{Arc, Barrier};

use regia_core::privacy::{
    REGISTRY_BUSY, add_secret, clear_secrets_for_test, crash_snapshot, hold_registry_for_test,
    registered_secrets, scrub_crash, scrub_log,
};

#[test]
fn scrub_crash_returns_while_another_thread_holds_the_registry_and_survives_a_poisoned_one() {
    clear_secrets_for_test();
    add_secret("first-secret-1234");

    // Another thread holds the registry for the whole of the crash scrub below.
    let held = Arc::new(Barrier::new(2));
    let done = Arc::new(Barrier::new(2));
    let holder = {
        let (held, done) = (held.clone(), done.clone());
        std::thread::spawn(move || {
            let guard = hold_registry_for_test();
            held.wait();
            done.wait();
            drop(guard);
        })
    };
    held.wait();
    let busy = scrub_crash("session first-secret-1234 id 76561190000000000 frame 7");
    let snapshot_complete = crash_snapshot().is_complete();
    done.wait();
    holder.join().expect("holder thread");
    assert!(!snapshot_complete);
    assert_eq!(
        busy,
        format!("session [redacted] id [redacted] frame 7\n{REGISTRY_BUSY}")
    );

    // Released: the registered secret is read again and no busy line is added.
    assert_eq!(scrub_crash("session first-secret-1234"), "session [redacted]");

    // A panic while the registry is held poisons it; every reader and writer still works.
    let poisoned = std::thread::spawn(|| {
        let _guard = hold_registry_for_test();
        panic!("panic while holding the registry");
    })
    .join();
    assert!(poisoned.is_err());
    add_secret("after-poison-5678");
    assert!(registered_secrets().iter().any(|s| s == "after-poison-5678"));
    assert_eq!(
        scrub_crash("a after-poison-5678 b first-secret-1234"),
        "a [redacted] b [redacted]"
    );
    assert_eq!(scrub_log("a after-poison-5678"), "a [redacted]");
    clear_secrets_for_test();
    assert!(registered_secrets().is_empty());
}
