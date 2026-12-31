// SPDX-License-Identifier: MPL-2.0
//! A `.bvh` file declares its frame count before its motion rows. This binary checks that the
//! declared count alone reserves no memory. Its own test binary: it installs a global allocator.

use regia_asset_pipeline::bvh_import::{BvhLimits, parse_bvh};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

#[test]
fn a_declared_frame_count_reserves_no_memory_the_file_cannot_fill() {
    let mut text = String::from("HIERARCHY\nROOT Hips\n{\nOFFSET 0 0 0\n");
    let channels = "CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n";
    text.push_str(channels);
    for joint in 0..40 {
        text.push_str(&format!("JOINT J{joint}\n{{\nOFFSET 0 1 0\n{channels}}}\n"));
    }
    text.push_str("}\nMOTION\nFrames: 1000000\nFrame Time: 0.0333333\n");
    let (result, peak) =
        alloc_counter::peak_bytes(|| parse_bvh(text.as_bytes(), &BvhLimits::default()).map(|_| ()));
    let err = result.expect_err("a file without its frame lines is an error");
    assert!(err.to_string().contains("0 frame lines"), "{err}");
    assert!(
        peak < 1 << 20,
        "{} bytes of BVH reserved {peak} bytes",
        text.len()
    );
}
