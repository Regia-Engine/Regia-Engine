// SPDX-License-Identifier: MPL-2.0
//! Generation tests: a stop at every stage leaves the old release current, refusals leave it untouched, rollback, a
//! damaged pointer, and which folders are kept.

use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

const PROGRAM: &str = "regia";

/// A temporary folder removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "regia-update-generations-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
        Self(dir)
    }

    fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    /// Writes a release archive with the given files below one top folder.
    fn archive(&self, name: &str, files: &[(&str, &str)]) -> (PathBuf, [u8; 32]) {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for (file, text) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, format!("release/{file}"), text.as_bytes())
                .unwrap_or_else(|err| panic!("{err}"));
        }
        let bytes = builder
            .into_inner()
            .and_then(flate2::write::GzEncoder::finish)
            .unwrap_or_else(|err| panic!("{err}"));
        let path = self.0.join(name);
        fs::write(&path, &bytes).unwrap_or_else(|err| panic!("{err}"));
        (path, digest::sha256(&bytes))
    }

    fn release(&self, version: &str) -> (PathBuf, [u8; 32], String) {
        let name = format!("regia-{version}.tar.gz");
        let (path, sum) = self.archive(&name, &[(PROGRAM, version), ("data/notes.txt", version)]);
        (path, sum, name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn install(store: &Generations, release: &(PathBuf, [u8; 32], String)) -> Result<Installed, GenerationError> {
    store.install(ArchiveKind::TarGz, &release.0, &release.2, &release.1, &[PROGRAM])
}

fn installed(store: &Generations, release: &(PathBuf, [u8; 32], String)) -> Installed {
    install(store, release).unwrap_or_else(|err| panic!("{err}"))
}

/// The text of the current generation's program: what a launcher would start.
fn running(store: &Generations) -> Option<String> {
    let current = store.current().unwrap_or_else(|err| panic!("{err}"))?;
    let dir = store.dir(&current.id);
    let text = fs::read_to_string(dir.join(PROGRAM)).unwrap_or_else(|err| panic!("{err}"));
    let data = fs::read_to_string(dir.join("data/notes.txt")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(text, data, "a generation is one release, never a mix");
    Some(text)
}

fn folders(store: &Generations) -> usize {
    fs::read_dir(store.root.join(FOLDER)).map_or(0, Iterator::count)
}

#[test]
fn an_interrupted_switch_leaves_the_old_generation_current() {
    for stage in [Stage::Copied, Stage::Unpacked, Stage::Placed] {
        let scratch = Scratch::new("stop");
        let mut store = Generations::new(scratch.root());
        installed(&store, &scratch.release("v1"));
        let next = scratch.release("v2");

        store.stop = Some(stage);
        let err = install(&store, &next).err();
        assert_eq!(
            err.as_ref().map(GenerationError::code),
            Some("stopped"),
            "{stage:?}"
        );
        store.stop = None;
        assert_eq!(running(&store).as_deref(), Some("v1"), "{stage:?}");

        let done = installed(&store, &next);
        assert!(done.changed, "{stage:?}");
        assert_eq!(running(&store).as_deref(), Some("v2"), "{stage:?}");
        assert_eq!(folders(&store), 2, "{stage:?}: no staging folder is left");
        assert!(!scratch.root().join(DOWNLOAD).exists(), "{stage:?}");
    }
}

#[test]
fn a_half_written_pointer_is_never_read() {
    let scratch = Scratch::new("tmp");
    let store = Generations::new(scratch.root());
    installed(&store, &scratch.release("v1"));
    fs::write(scratch.root().join("current.tmp"), "{\"format\": 1, \"cur")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(running(&store).as_deref(), Some("v1"));
    installed(&store, &scratch.release("v2"));
    assert_eq!(running(&store).as_deref(), Some("v2"));
}

#[test]
fn a_refused_release_changes_nothing() {
    let scratch = Scratch::new("refuse");
    let store = Generations::new(scratch.root());
    installed(&store, &scratch.release("v1"));
    let (path, sum, name) = scratch.release("v2");
    let refuse = |path: &Path, name: &str, sum: &[u8; 32]| {
        let result = store.install(ArchiveKind::TarGz, path, name, sum, &[PROGRAM]);
        assert_eq!(running(&store).as_deref(), Some("v1"));
        assert_eq!(folders(&store), 1);
        assert!(!scratch.root().join(DOWNLOAD).exists());
        result.err().map(|err| err.code())
    };

    let other = digest::sha256(b"other");
    assert_eq!(refuse(&path, &name, &other), Some("hash_mismatch"));
    let claimed = published::object_name(&name, &other);
    assert_eq!(refuse(&path, &claimed, &sum), Some("name_not_digest"));
    assert_eq!(refuse(&path, "../v2.tar.gz", &sum), Some("bad_name"));
    assert_eq!(refuse(&scratch.0.join("absent"), &name, &sum), Some("io"));

    let (empty, empty_sum) = scratch.archive("empty.tar.gz", &[("readme.txt", "x"), ("b.txt", "y")]);
    assert_eq!(
        refuse(&empty, "empty.tar.gz", &empty_sum),
        Some("program_missing")
    );
    let junk = scratch.0.join("junk.tar.gz");
    fs::write(&junk, b"not an archive").unwrap_or_else(|err| panic!("{err}"));
    let junk_sum = digest::sha256(b"not an archive");
    assert_eq!(refuse(&junk, "junk.tar.gz", &junk_sum), Some("unpack_failed"));
}

#[test]
fn rollback_swaps_the_two_kept_generations() {
    let scratch = Scratch::new("rollback");
    let store = Generations::new(scratch.root());
    let code = |result: Result<Generation, GenerationError>| result.err().map(|err| err.code());
    assert_eq!(code(store.roll_back()), Some("no_previous"));
    assert!(!scratch.root().exists(), "a refused rollback creates nothing");

    let first = scratch.release("v1");
    let second = scratch.release("v2");
    installed(&store, &first);
    assert_eq!(code(store.roll_back()), Some("no_previous"));
    installed(&store, &second);
    let back = store.roll_back().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(back.name, first.2);
    assert_eq!(running(&store).as_deref(), Some("v1"));
    store.roll_back().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(running(&store).as_deref(), Some("v2"));

    fs::remove_dir_all(store.dir(&hex::encode(&first.1))).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(code(store.roll_back()), Some("generation_missing"));
    assert_eq!(running(&store).as_deref(), Some("v2"));
}

#[test]
fn two_generations_are_kept_and_foreign_folders_stay() {
    let scratch = Scratch::new("prune");
    let store = Generations::new(scratch.root());
    let releases = ["v1", "v2", "v3"].map(|version| scratch.release(version));
    let foreign = scratch.root().join(FOLDER).join("notes");
    fs::create_dir_all(&foreign).unwrap_or_else(|err| panic!("{err}"));
    for release in &releases {
        installed(&store, release);
    }
    assert!(foreign.is_dir());
    assert!(!store.dir(&hex::encode(&releases[0].1)).exists());
    let previous = store.previous().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(previous.map(|old| old.name), Some(releases[1].2.clone()));

    let again = installed(&store, &releases[2]);
    assert!(!again.changed);
    assert_eq!(again.previous.map(|old| old.name), Some(releases[1].2.clone()));
    let older = installed(&store, &releases[1]);
    assert!(older.changed);
    assert_eq!(running(&store).as_deref(), Some("v2"));
}

#[test]
fn a_generation_that_lost_its_program_is_unpacked_again() {
    let scratch = Scratch::new("repair");
    let store = Generations::new(scratch.root());
    let release = scratch.release("v1");
    let done = installed(&store, &release);
    fs::remove_file(store.dir(&done.generation.id).join(PROGRAM)).unwrap_or_else(|err| panic!("{err}"));
    assert!(!installed(&store, &release).changed);
    assert_eq!(running(&store).as_deref(), Some("v1"));
}

#[test]
fn a_damaged_pointer_is_an_error_not_an_empty_store() {
    let scratch = Scratch::new("pointer");
    let store = Generations::new(scratch.root());
    let release = scratch.release("v1");
    installed(&store, &release);
    let id = "a".repeat(64);
    for text in [
        String::new(),
        "{}".to_owned(),
        format!(r#"{{"format":2,"current":{{"id":"{id}","name":"a"}},"previous":null}}"#),
        r#"{"format":1,"current":{"id":"../../etc","name":"a"},"previous":null}"#.to_owned(),
        format!(r#"{{"format":1,"current":{{"id":"{id}","name":"../a"}},"previous":null}}"#),
        format!(r#"{{"format":1,"current":{{"id":"{id}","name":"a"}},"previous":{{"id":"x","name":"a"}}}}"#),
    ] {
        fs::write(scratch.root().join(POINTER), &text).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            store.current().err().map(|err| err.code()),
            Some("bad_pointer"),
            "{text}"
        );
        assert_eq!(
            install(&store, &release).err().map(|err| err.code()),
            Some("bad_pointer"),
            "{text}"
        );
        assert_eq!(
            folders(&store),
            1,
            "{text}: nothing is removed under a damaged pointer"
        );
    }
}

#[test]
fn a_second_update_at_the_same_time_is_refused() {
    let scratch = Scratch::new("busy");
    let store = Generations::new(scratch.root());
    let release = scratch.release("v1");
    installed(&store, &release);
    let lock = store.lock().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        install(&store, &release).err().map(|err| err.code()),
        Some("busy")
    );
    assert_eq!(store.roll_back().err().map(|err| err.code()), Some("busy"));
    drop(lock);
    assert!(!installed(&store, &release).changed);
}
