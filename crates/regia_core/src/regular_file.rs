// SPDX-License-Identifier: MPL-2.0
//! Opening a file that has to be a regular file (ADR-16830).
//!
//! A plain open of a FIFO waits until another program opens the other end, a device node can wait
//! for ever or do something when it is opened, and on Windows a name such as `NUL` or
//! `\\server\pipe\x` opens something that is not on a disk. A settings file, a manifest or a download
//! is none of these, so a program that reads one goes through this module:
//!
//! 1. the kind of file is checked before the open, so nothing but a regular file is opened;
//! 2. the open itself does not wait, on every Unix (`O_NONBLOCK`, which does nothing to a regular
//!    file), because the file can be replaced between the check and the open;
//! 3. the kind is asked again of the open file, which can no longer be replaced.
//!
//! Links are followed: a settings file that is a symlink into a dotfiles folder is normal. A caller
//! that must not follow one uses [`crate::project_path::read_regular_capped`].

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result, Write as _};
use std::path::Path;

/// The text of the error for a FIFO, a socket, a device, a folder or a Windows name that is not a
/// file on a disk. Its kind is [`ErrorKind::InvalidInput`].
pub const NOT_REGULAR: &str = "not a regular file";

fn refused() -> Error {
    Error::new(ErrorKind::InvalidInput, NOT_REGULAR)
}

/// [`File::open`] for a regular file. It never waits.
///
/// # Errors
/// [`NOT_REGULAR`] for anything else, or the I/O error of the check or the open.
pub fn open(path: impl AsRef<Path>) -> Result<File> {
    open_with(path, OpenOptions::new().read(true))
}

/// [`File::create`] for a path that names a regular file or nothing. It never waits, and what is
/// not a regular file is refused before anything is written.
///
/// # Errors
/// As [`open`].
pub fn create(path: impl AsRef<Path>) -> Result<File> {
    open_with(path, OpenOptions::new().write(true).create(true).truncate(true))
}

/// Opens `path` with `options`, which gain the flag that keeps the open from waiting. A missing file
/// is left to the options: a read answers "not found", a create makes it.
///
/// # Errors
/// As [`open`].
pub fn open_with(path: impl AsRef<Path>, options: &mut OpenOptions) -> Result<File> {
    let path = path.as_ref();
    check_path(path)?;
    crate::platform::open_without_waiting(options);
    let file = options.open(path)?;
    check_open(&file)?;
    Ok(file)
}

/// The check before an open: `path` names a regular file, through links, or nothing.
///
/// # Errors
/// [`NOT_REGULAR`], or the I/O error of the lookup.
pub fn check_path(path: &Path) -> Result<()> {
    check_name(path)?;
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(refused()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// The part of [`check_path`] that looks nothing up: on Windows, `path` does not name a device.
///
/// # Errors
/// [`NOT_REGULAR`], or the I/O error of making the path absolute.
pub(crate) fn check_name(path: &Path) -> Result<()> {
    if cfg!(windows) {
        // The full path spells a device name as `\\.\NUL`, whatever folder it was given in.
        let full = std::path::absolute(path)?;
        if names_a_device(&full.to_string_lossy()) {
            return Err(refused());
        }
    }
    Ok(())
}

/// The check after an open: `file` is a regular file, on a disk on Windows.
///
/// # Errors
/// [`NOT_REGULAR`], or the I/O error of the query.
pub fn check_open(file: &File) -> Result<()> {
    // The disk check comes first: Windows cannot answer the metadata of some pipes and consoles.
    if crate::platform::is_on_disk(file) && file.metadata()?.is_file() {
        return Ok(());
    }
    Err(refused())
}

/// Whether the full Windows path `path` names a device, a pipe or a mail slot by its form alone, so it
/// can be refused without being looked up: a lookup of a remote pipe connects to its server.
///
/// `\\.\…` is a device. Below `\\?\` only a drive, a volume and a UNC share lie on a disk. The shares
/// `pipe` and `mailslot` of a server are not folders.
#[must_use]
pub fn names_a_device(path: &str) -> bool {
    let path = path.replace('/', "\\");
    let Some(rest) = path.strip_prefix(r"\\") else {
        // The object manager's own spelling of a path.
        return path.starts_with(r"\??\");
    };
    let is = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let not_a_folder = |share: Option<&str>| share.is_some_and(|s| is(s, "pipe") || is(s, "mailslot"));
    let mut parts = rest.split('\\');
    match parts.next() {
        Some(".") => true,
        Some("?") => {
            let root = parts.next().unwrap_or_default();
            if is(root, "UNC") {
                return not_a_folder(parts.nth(1));
            }
            let drive = matches!(root.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
            let volume = root.get(..7).is_some_and(|head| is(head, "Volume{"));
            !drive && !volume
        }
        Some(_) => not_a_folder(parts.next()),
        None => false,
    }
}

/// The bytes of the regular file `path`.
///
/// # Errors
/// As [`open`], and the I/O error of the read.
pub fn read(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The text of the regular file `path`.
///
/// # Errors
/// As [`read`]; [`ErrorKind::InvalidData`] when it is not UTF-8.
pub fn read_to_string(path: impl AsRef<Path>) -> Result<String> {
    let mut text = String::new();
    open(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// [`std::fs::write`] for a path that names a regular file or nothing.
///
/// # Errors
/// As [`create`], and the I/O error of the write.
pub fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> Result<()> {
    create(path)?.write_all(bytes.as_ref())
}

/// [`std::fs::copy`] for a regular file: neither end waits, and neither is anything but a file.
///
/// # Errors
/// As [`open`] and [`create`], and the I/O error of the copy.
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<u64> {
    let mut source = open(from)?;
    let permissions = source.metadata()?.permissions();
    let mut target = create(to)?;
    let copied = std::io::copy(&mut source, &mut target)?;
    target.set_permissions(permissions)?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_names_that_are_not_on_a_disk_are_known_by_their_form() {
        for device in [
            r"\\.\NUL",
            r"\\.\COM1",
            r"\\.\pipe\x",
            r"\\.\PhysicalDrive0",
            "//./NUL",
            r"\\?\pipe\x",
            r"\\?\GLOBALROOT\Device\x",
            r"\\?\UNC\server\pipe\x",
            r"\\server\pipe\x",
            r"\\server\PIPE\x",
            r"\\server\mailslot\x",
            r"\??\C:\x",
        ] {
            assert!(names_a_device(device), "{device}");
        }
        for file in [
            r"C:\x\pipe\y",
            r"\\?\C:\x",
            r"\\?\Volume{4c1b02c1-d990-11dc-99ae-806e6f6e6963}\x",
            r"\\?\UNC\server\share\x",
            r"\\server\share\pipe",
            "/dev/null",
            "relative",
            "",
        ] {
            assert!(!names_a_device(file), "{file}");
        }
    }

    #[test]
    fn a_regular_file_is_read_written_and_copied() {
        let dir = regia_test_utils::unique_temp_dir("regular-file");
        let (one, two) = (dir.join("one"), dir.join("two"));
        std::fs::write(&one, "text").expect("fixture");
        assert_eq!(read(&one).expect("bytes"), b"text");
        assert_eq!(copy(&one, &two).expect("copy"), 4);
        assert_eq!(read_to_string(&two).expect("text"), "text");
        drop(create(&two).expect("an existing file is emptied"));
        assert_eq!(read(&two).expect("bytes"), b"");
        let missing = open(dir.join("missing")).expect_err("nothing there");
        assert_eq!(missing.kind(), ErrorKind::NotFound);
        let folder = open(&dir).expect_err("a folder");
        assert_eq!(folder.to_string(), NOT_REGULAR);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A FIFO without a writer, a socket, a device and a folder are refused, and nothing waits.
    #[test]
    fn special_files_are_refused_at_once() {
        use regia_test_utils::path_escapes::{SpecialFiles, answers_at_once};
        let dir = regia_test_utils::unique_temp_dir("special-files");
        let table = SpecialFiles::new(&dir, "x");
        for (name, why) in &table.skipped {
            println!("skipped: {name}: {why}");
        }
        for (name, path) in &table.rows {
            for (what, call) in [
                ("read", (|p| open(p).map(drop)) as fn(&Path) -> Result<()>),
                ("create", |p| create(p).map(drop)),
                ("copy", |p| copy(p, p.with_extension("copy")).map(drop)),
                ("capped read", |p| {
                    crate::project_path::read_regular_capped(p, 16).map(drop)
                }),
            ] {
                let path = path.clone();
                let context = format!("{what} of a {name}");
                let refused = answers_at_once(&context, move || call(&path)).expect_err(&context);
                assert_eq!(refused.to_string(), NOT_REGULAR, "{context}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The file is replaced by a FIFO after the check: the open does not wait, and the check of the
    /// open file refuses it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_swapped_in_after_the_check_is_refused_at_once() {
        use regia_test_utils::path_escapes::{SpecialFiles, answers_at_once};
        let dir = regia_test_utils::unique_temp_dir("fifo-swap");
        let table = SpecialFiles::new(&dir, "x");
        let Some((_, fifo)) = table.rows.iter().find(|(name, _)| *name == "FIFO").cloned() else {
            println!("skipped: {:?}", table.skipped);
            return;
        };
        let refused = answers_at_once("a swapped FIFO", move || {
            let mut options = OpenOptions::new();
            options.read(true);
            crate::platform::open_without_waiting(&mut options);
            check_open(&options.open(fifo)?)
        });
        assert_eq!(refused.expect_err("a FIFO").to_string(), NOT_REGULAR);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn the_null_device_is_refused_in_any_folder() {
        for name in ["NUL", r"\\.\NUL"] {
            let refused = open(name).expect_err("a device");
            assert_eq!(refused.to_string(), NOT_REGULAR, "{name}");
        }
        // Opened by other code, the open file still says that it is not on a disk.
        let null = File::open("NUL").expect("the null device");
        assert_eq!(check_open(&null).expect_err("a device").to_string(), NOT_REGULAR);
    }
}
