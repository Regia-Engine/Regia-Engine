// SPDX-License-Identifier: MPL-2.0
//! The actual M1 sample in software WebGPU and WebGL2. No new golden is created.
#![cfg(not(target_arch = "wasm32"))]

use std::path::PathBuf;

#[path = "../../../tools/web_browser_driver.rs"]
mod browser;

#[test]
fn browser_sample_presents_120_color_frames_on_both_backends() {
    let required = std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1");
    let dist = std::env::var_os("REGIA_HELLO_WEB_DIST").map(PathBuf::from);
    let chrome = std::env::var_os("REGIA_HEADLESS_CHROME").map(PathBuf::from);
    let (Some(dist), Some(chrome)) = (dist, chrome) else {
        assert!(!required, "set REGIA_HELLO_WEB_DIST and REGIA_HEADLESS_CHROME");
        eprintln!("hello browser test not run: dist/browser not configured");
        return;
    };
    let module = std::env::var("REGIA_HELLO_WEB_MODULE").unwrap_or_else(|_| "hello_window".into());
    let page = String::from_utf8_lossy(include_bytes!("../../../samples/hello_window/tests/web.html"))
        .replace("./hello_window.js", &format!("./{module}.js"));
    for (backend, expected, fallback) in [
        ("webgpu", "webgpu", false),
        ("webgl2", "webgl2", false),
        ("auto", "webgpu", false),
        ("auto", "webgl2", true),
    ] {
        let profile = regia_test_utils::TempDir::new("hello-web-chrome");
        let result = browser::run(
            &chrome,
            dist.clone(),
            &module,
            page.as_bytes(),
            &format!("backend={backend}&fallback={fallback}&expected={expected}"),
            &[
                "--use-gl=angle",
                "--use-angle=swiftshader",
                "--enable-unsafe-swiftshader",
                "--enable-unsafe-webgpu",
                "--use-webgpu-adapter=swiftshader",
                "--enable-features=Vulkan,WebGPU",
                "--ignore-gpu-blocklist",
                "--autoplay-policy=no-user-gesture-required",
            ],
            profile.path(),
        );
        let result = result.expect("browser must report");
        assert!(probe_accounts_every_frame(&result, expected), "{result}");
        println!("{result}");
    }
}

/// Host-side check of a hello probe `ok:` report: 120 presents on `expected`, every frame either
/// presented or ran before the canvas's first layout (`frame_count == 120 + awaiting_layout`), and
/// no skipped present or suspended submit. The probe's 12 counters are followed by its pixel
/// result (`max_error=`) and any later suffix fields (the audio clock), which the probe checks.
fn probe_accounts_every_frame(result: &str, expected: &str) -> bool {
    let Some(detail) = result.strip_prefix("ok:") else {
        return false;
    };
    let values: Vec<&str> = detail.split(',').collect();
    let awaiting = values
        .get(11)
        .and_then(|value| value.strip_prefix("awaiting_layout="))
        .and_then(|value| value.parse::<u64>().ok());
    let frames = values.get(2).and_then(|value| value.parse::<u64>().ok());
    values.len() >= 13
        && values[12].starts_with("max_error=")
        && values[0] == expected
        && values[1] == "120"
        && values[7] == "0"
        && values[8] == "0"
        && awaiting
            .zip(frames)
            .is_some_and(|(awaiting, frames)| frames == 120 + awaiting)
}
