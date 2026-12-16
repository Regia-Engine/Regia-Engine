// SPDX-License-Identifier: MPL-2.0
//! A crash-report field scrubbed while another thread holds the secret registry. One test per
//! binary: it holds the process-wide registry, which every other test in the process would see.

use std::sync::{Arc, Barrier};

use regia_core::privacy::{REGISTRY_BUSY, add_secret, clear_secrets_for_test, hold_registry_for_test};
use regia_platform::crash::scrub_field;

/// A field (a file name, an upload header, one line of a report) fails closed while the registry
/// is held, but never gains the `[registry busy]` line or a line break: that line is added once per
/// report, not once per field.
#[test]
fn a_field_scrubbed_while_the_registry_is_held_fails_closed_without_a_busy_line() {
    clear_secrets_for_test();
    add_secret("field-secret-90210");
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
    let plain = scrub_field("frame 7 ok");
    let name = scrub_field("session-field-secret-90210.log");
    done.wait();
    holder.join().expect("holder thread");
    assert_eq!(plain, "frame 7 ok");
    assert_eq!(name, "[redacted]");
    for field in [&plain, &name] {
        assert!(!field.contains(REGISTRY_BUSY) && !field.contains('\n'), "{field}");
    }
    assert_eq!(scrub_field("x field-secret-90210"), "x [redacted]");
    clear_secrets_for_test();
}
