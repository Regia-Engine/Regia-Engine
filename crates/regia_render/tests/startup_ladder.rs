// SPDX-License-Identifier: MPL-2.0
//! The graphics start-up ladder (ADR-16006): a failed rung steps down to the next one, the rung
//! that worked is recorded and the next start begins there, and a ladder with no working rung ends
//! in a launch refusal naming every rung's error. No GPU is touched: each rung's attempt is a
//! closure, the way the window path's device request is.

use regia_render::startup_ladder::{
    BackendChoice, BackendPickFallback, LADDER_RECORD_FILE, StartupLadder, StartupRung,
};

#[test]
fn a_failed_first_rung_lands_on_the_second_records_it_and_the_next_start_begins_there() {
    let dir = regia_test_utils::unique_temp_dir("ladder-step");
    let ladder = StartupLadder::for_os("linux", Some(&dir)).with_injected_failures(&[StartupRung::Preferred]);
    assert_eq!(ladder.start(), StartupRung::Preferred);
    let mut tried = Vec::new();
    let landed = ladder
        .climb(|rung| {
            tried.push(rung);
            Ok::<_, String>(rung)
        })
        .unwrap_or_else(|failure| panic!("the ladder should land: {failure}"));
    // The injected failure stops `preferred` before the attempt runs; Linux has no second native
    // backend, so the next rung is `reduced`.
    assert_eq!(tried, vec![StartupRung::Reduced]);
    assert_eq!(landed.rung, StartupRung::Reduced);
    assert_eq!(landed.value, StartupRung::Reduced);
    assert_eq!(landed.attempts.len(), 2);
    assert!(
        landed.attempts[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("injected"))
    );
    assert!(
        dir.join(LADDER_RECORD_FILE).is_file(),
        "the working rung is recorded"
    );

    let next = StartupLadder::for_os("linux", Some(&dir));
    assert_eq!(
        next.start(),
        StartupRung::Reduced,
        "the next start begins on the recorded rung"
    );
    let mut tried = Vec::new();
    let landed = next
        .climb(|rung| {
            tried.push(rung);
            Ok::<_, String>(())
        })
        .unwrap_or_else(|failure| panic!("{failure}"));
    assert_eq!(tried, vec![StartupRung::Reduced]);
    assert_eq!(landed.rung, StartupRung::Reduced);
}

#[test]
fn windows_tries_the_other_native_backend_second() {
    let dir = regia_test_utils::unique_temp_dir("ladder-windows");
    let ladder =
        StartupLadder::for_os("windows", Some(&dir)).with_injected_failures(&[StartupRung::Preferred]);
    let landed = ladder
        .climb(Ok::<_, String>)
        .unwrap_or_else(|failure| panic!("{failure}"));
    assert_eq!(landed.rung, StartupRung::OtherNative);
    assert_eq!(
        StartupLadder::for_os("windows", Some(&dir)).start(),
        StartupRung::OtherNative
    );
}

#[test]
fn every_rung_failing_ends_in_a_refusal_naming_the_reason_and_clears_the_record() {
    let dir = regia_test_utils::unique_temp_dir("ladder-refuse");
    // A record from an earlier launch: the refusal clears it so the next launch starts at the top.
    let first = StartupLadder::for_os("linux", Some(&dir)).with_injected_failures(&[StartupRung::Preferred]);
    first
        .climb(Ok::<_, String>)
        .unwrap_or_else(|failure| panic!("{failure}"));
    assert_eq!(
        StartupLadder::for_os("linux", Some(&dir)).start(),
        StartupRung::Reduced
    );

    let ladder = StartupLadder::for_os("linux", Some(&dir));
    let failure = match ladder.climb(|rung| Err::<(), _>(format!("{} device request refused", rung.name()))) {
        Ok(_) => panic!("no rung works, so the ladder must fail"),
        Err(failure) => failure,
    };
    let refusal = failure.refusal();
    assert_eq!(refusal.code(), "no_usable_gpu");
    let message = refusal.message();
    assert!(message.contains("no usable GPU"), "{message}");
    assert!(message.contains("reduced device request refused"), "{message}");
    assert!(message.contains("software device request refused"), "{message}");
    assert!(!message.contains('\n'), "one line: {message}");
    assert!(
        !dir.join(LADDER_RECORD_FILE).exists(),
        "a failed ladder leaves no record"
    );
    assert_eq!(
        StartupLadder::for_os("linux", Some(&dir)).start(),
        StartupRung::Preferred
    );
}

#[test]
fn a_record_from_another_engine_version_is_ignored() {
    let dir = regia_test_utils::unique_temp_dir("ladder-version");
    std::fs::write(dir.join(LADDER_RECORD_FILE), "rung=software\nversion=0.0.1\n")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        StartupLadder::for_os("linux", Some(&dir)).start(),
        StartupRung::Preferred
    );
}

#[test]
fn rung_names_parse_back_and_the_injection_list_reads_names() {
    for rung in StartupRung::ALL {
        assert_eq!(StartupRung::parse(rung.name()), Some(rung));
    }
    assert_eq!(
        StartupRung::parse_list("preferred, software"),
        vec![StartupRung::Preferred, StartupRung::Software]
    );
    assert_eq!(StartupRung::parse("nonsense"), None);
}

#[test]
fn a_picked_backend_that_fails_does_not_step_down_and_offers_the_safer_backend() {
    let dir = regia_test_utils::unique_temp_dir("ladder-picked");
    // The record of an automatic start: a pick neither follows it nor changes it.
    std::fs::write(
        dir.join(LADDER_RECORD_FILE),
        format!("rung=reduced\nversion={}\n", env!("CARGO_PKG_VERSION")),
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let cases = [
        (
            "windows",
            wgpu::Backend::Vulkan,
            StartupRung::Preferred,
            BackendChoice::UserPicked(wgpu::Backend::Dx12),
        ),
        (
            "windows",
            wgpu::Backend::Dx12,
            StartupRung::OtherNative,
            BackendChoice::Auto,
        ),
        (
            "linux",
            wgpu::Backend::Vulkan,
            StartupRung::Preferred,
            BackendChoice::Auto,
        ),
        (
            "macos",
            wgpu::Backend::Metal,
            StartupRung::Preferred,
            BackendChoice::Auto,
        ),
    ];
    for (os, backend, rung, offer) in cases {
        let ladder = StartupLadder::for_os(os, Some(&dir))
            .with_backend_choice(BackendChoice::UserPicked(backend))
            .with_injected_failures(&[rung]);
        let mut tried = Vec::new();
        let failure = match ladder.climb(|rung| {
            tried.push(rung);
            Ok::<_, String>(())
        }) {
            Ok(landed) => panic!("{os} {backend:?}: stepped down to {:?}", landed.rung),
            Err(failure) => failure,
        };
        assert_eq!(tried, vec![], "{os} {backend:?}: no other rung is tried");
        assert_eq!(failure.attempts.len(), 1, "{os} {backend:?}");
        assert_eq!(failure.attempts[0].rung, rung, "{os} {backend:?}");
        let picked = failure
            .picked
            .as_ref()
            .unwrap_or_else(|| panic!("{os} {backend:?}: the error carries the pick"));
        assert_eq!(picked.backend, backend);
        assert_eq!(picked.offer, offer, "{os} {backend:?}");
        assert!(picked.error.contains("injected"), "{}", picked.error);

        let refusal = failure.refusal();
        assert_eq!(refusal.code(), "picked_backend_failed");
        let message = refusal.message();
        let name = BackendChoice::UserPicked(backend).name();
        assert!(message.contains(&format!("`{name}`")), "{message}");
        assert!(message.contains(&format!("`{}`", offer.name())), "{message}");
        assert_eq!(
            StartupLadder::for_os(os, Some(&dir)).start(),
            StartupRung::Reduced,
            "{os} {backend:?}: the automatic start's record is unchanged"
        );
    }
}

#[test]
fn the_same_first_backend_failure_with_auto_steps_down() {
    for (os, second) in [
        ("windows", StartupRung::OtherNative),
        ("linux", StartupRung::Reduced),
    ] {
        let dir = regia_test_utils::unique_temp_dir("ladder-auto");
        let landed = StartupLadder::for_os(os, Some(&dir))
            .with_backend_choice(BackendChoice::Auto)
            .with_injected_failures(&[StartupRung::Preferred])
            .climb(Ok::<_, String>)
            .unwrap_or_else(|failure| panic!("{os}: {failure}"));
        assert_eq!(landed.rung, second, "{os}");
        assert_eq!(landed.attempts.len(), 2, "{os}");
        assert_eq!(StartupLadder::for_os(os, Some(&dir)).start(), second, "{os}");
    }
}

#[test]
fn a_picked_backend_opens_only_that_backend() {
    let ladder = StartupLadder::for_os("windows", None);
    assert_eq!(
        ladder.backends_for(StartupRung::Preferred),
        wgpu::Backends::DX12 | wgpu::Backends::VULKAN
    );
    for (backend, set) in [
        (wgpu::Backend::Vulkan, wgpu::Backends::VULKAN),
        (wgpu::Backend::Dx12, wgpu::Backends::DX12),
    ] {
        let ladder = ladder
            .clone()
            .with_backend_choice(BackendChoice::UserPicked(backend));
        assert_eq!(ladder.backends_for(ladder.start()), set);
        // Safe mode lowers the limits and stays on the picked backend.
        let safe = ladder.starting_at_most(StartupRung::Reduced);
        assert_eq!(safe.start(), StartupRung::Reduced);
        assert_eq!(safe.backends_for(safe.start()), set);
    }
}

/// Only the host's decision changes a pick: with its fallback the ladder starts on the choice it
/// gives, and a choice that has failed already ends the launch instead of looping.
#[test]
fn a_host_fallback_decides_what_starts_after_a_failed_pick() {
    let vulkan = BackendChoice::UserPicked(wgpu::Backend::Vulkan);
    let dx12 = BackendChoice::UserPicked(wgpu::Backend::Dx12);
    let ladder = StartupLadder::for_os("windows", None)
        .with_backend_choice(vulkan)
        .with_injected_failures(&[StartupRung::Preferred]);
    let open = |ladder: &StartupLadder, rung| Ok::<_, String>(ladder.backends_for(rung));

    let accept = BackendPickFallback::new(|failure| Some(failure.offer));
    let landed = ladder
        .climb_or_ask(Some(&accept), open)
        .unwrap_or_else(|failure| panic!("{failure}"));
    assert_eq!(landed.choice, dx12);
    assert_eq!(landed.value, wgpu::Backends::DX12);

    let refuse = BackendPickFallback::new(|_| None);
    let insist = BackendPickFallback::new(move |_| Some(vulkan));
    for fallback in [None, Some(&refuse), Some(&insist)] {
        let failure = ladder.climb_or_ask(fallback, open).err();
        let picked = failure.and_then(|failure| failure.picked);
        assert_eq!(picked.map(|picked| picked.offer), Some(dx12), "{fallback:?}");
    }
}
