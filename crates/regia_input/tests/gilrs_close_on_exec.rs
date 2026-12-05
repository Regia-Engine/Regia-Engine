// SPDX-License-Identifier: MPL-2.0
//! The real gilrs backend (ADR-11031): `gilrs::Gilrs::new()` on Linux opens its hotplug
//! `epoll` and `eventfd` without close-on-exec (gilrs-core 0.6.8); after
//! `regia_platform::process::seal_inheritable_handles` neither is inheritable, and the start-up set
//! is untouched. Skips (with a line) when gilrs cannot start on the host.

#![cfg(all(target_os = "linux", feature = "devices"))]

#[test]
fn gilrs_handles_are_inheritable_until_sealed() {
    let startup = regia_platform::process::record_startup_handles().expect("startup handles");
    let gilrs = match gilrs::Gilrs::new() {
        Ok(gilrs) => gilrs,
        Err(error) => {
            println!("gilrs_close_on_exec: skipped, gilrs did not start ({error})");
            return;
        }
    };
    let is_backend = |target: &str| target == "anon_inode:[eventpoll]" || target == "anon_inode:[eventfd]";
    let before = regia_platform::process::inheritable_handles().expect("the descriptor list");
    let backend: Vec<_> = before
        .iter()
        .filter(|h| !h.at_startup && is_backend(&h.target))
        .cloned()
        .collect();
    assert!(
        !backend.is_empty(),
        "gilrs-core opened its epoll/eventfd without close-on-exec (if a newer gilrs sets the flag, \
         this control no longer applies): {before:?}"
    );
    let report = regia_platform::process::seal_inheritable_handles().expect("seal");
    for h in &backend {
        assert!(
            report.sealed.iter().any(|s| s.fd == h.fd),
            "{h:?} sealed: {report:?}"
        );
    }
    let after = regia_platform::process::inheritable_handles().expect("the descriptor list");
    assert!(
        after.iter().all(|h| !backend.iter().any(|b| b.fd == h.fd)),
        "still inheritable: {after:?}"
    );
    assert!(
        after.iter().filter(|h| !h.kept).all(|h| startup.contains(&h.fd)),
        "only start-up handles left: {after:?}"
    );
    drop(gilrs);
}
