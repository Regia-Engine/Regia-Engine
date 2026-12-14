// SPDX-License-Identifier: MPL-2.0
//! A cache read participates in the user disk-cache LRU (ADR-11296).
use regia_platform::{DirMount, MountPoint, Vfs, VfsPath, cache_cap};
use std::{
    collections::HashSet,
    fs,
    time::{Duration, SystemTime},
};

#[test]
fn reading_an_old_cached_asset_keeps_it_ahead_of_an_unused_file() {
    for stream in [false, true] {
        check_read_recency(stream);
    }
}

fn check_read_recency(stream: bool) {
    let dir = regia_test_utils::TempDir::new("cache-read-recency");
    let used = dir.path().join("used");
    let unused = dir.path().join("unused");
    for (path, seconds) in [(&used, 1), (&unused, 2)] {
        fs::write(path, [1; 4]).expect("test operation");
        fs::File::options()
            .write(true)
            .open(path)
            .expect("test operation")
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
            .expect("test operation");
    }
    let mut vfs = Vfs::new();
    vfs.mount(MountPoint::Cache, DirMount::writable(dir.path()));
    let path = VfsPath::parse("cache://used").expect("test operation");
    if stream {
        use std::io::Read;
        let mut bytes = Vec::new();
        vfs.open_stream(&path)
            .expect("test operation")
            .read_to_end(&mut bytes)
            .expect("test operation");
        assert_eq!(bytes, vec![1; 4]);
    } else {
        assert_eq!(vfs.read_sync(&path).expect("test operation").as_ref(), &[1; 4]);
    }
    let report = cache_cap::evict_to(dir.path(), 4, &HashSet::new()).expect("test operation");
    assert_eq!(report.removed_count, 1);
    assert!(used.exists());
    assert!(!unused.exists());
}
