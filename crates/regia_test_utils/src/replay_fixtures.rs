// SPDX-License-Identifier: MPL-2.0
//! Unchanged replay fixtures materialized under build output.

use std::{fs, io, path::PathBuf};

/// Locate a frozen replay by its filename stem, independently of its stored representation.
/// Binary and hex inputs produce identical raw files under build output, outside the source tree.
///
/// # Errors
/// Returns a filesystem error or `NotFound` for an unknown stem. The stem is compared with
/// directory entries, so it cannot redirect the lookup through a path component.
pub fn replay_fixture_path(stem: &str) -> io::Result<PathBuf> {
    for directory in ["replay", "replay_scene/replays"] {
        for entry in fs::read_dir(PathBuf::from(env!("OUT_DIR")).join(directory))? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_file() && path.file_stem().is_some_and(|name| name == stem) {
                return Ok(path);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "unknown replay fixture stem",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn materialized_replays_keep_the_original_independent_pins() {
        let count: usize = ["replay", "replay_scene/replays"]
            .into_iter()
            .map(|directory| {
                fs::read_dir(PathBuf::from(env!("OUT_DIR")).join(directory))
                    .expect("fixture directory")
                    .count()
            })
            .sum();
        assert_eq!(count, 7);
        for (stem, length, hash) in [
            ("v3_every_record", 699, 0x516f_c85a_2cf2_7110_u64),
            ("v2_no_fulls", 264, 0xdf46_c59e_e073_596b),
            ("v4_future", 153, 0x9b51_96b7_fd2f_6feb),
            ("v3_unknown_tag", 153, 0x4947_751a_6d28_2c1e),
            ("v4_extensions", 801, 0xc804_0395_3397_0aa3),
            ("v5_extension", 861, 0x630c_b842_804b_486c),
        ] {
            let path = replay_fixture_path(stem).expect("fixture path");
            assert_eq!(
                path.extension().expect("extension").as_encoded_bytes(),
                &[100, 111, 50, 55, 114, 101, 112, 108, 97, 121]
            );
            let data = fs::read(path).expect("fixture bytes");
            assert_eq!(data.len(), length, "{stem}");
            let actual = data.iter().fold(0xcbf2_9ce4_8422_2325_u64, |value, byte| {
                (value ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
            });
            assert_eq!(actual, hash, "{stem}");
        }
        let scene = fs::read(replay_fixture_path("tiny").expect("scene fixture")).expect("scene bytes");
        assert_eq!(&scene[..4], &[0x44, 0x4f, 0x32, 0x37]);
        assert_eq!(
            replay_fixture_path("../v3_every_record")
                .expect_err("stem only")
                .kind(),
            io::ErrorKind::NotFound
        );
    }
}
