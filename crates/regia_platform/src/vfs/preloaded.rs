// SPDX-License-Identifier: MPL-2.0
//! Read-only preloaded bytes for asynchronous platform sources.

use std::collections::BTreeMap;
use std::io::{self, Cursor};

use super::{MountPoint, VfsDirEntry, VfsMount, VfsPath, VfsReader};

/// A read-only VFS mount whose files have already been loaded.
/// No HTTP, blocking IO or worker is started by a read.
#[derive(Debug, Default)]
pub struct PreloadedMount {
    files: BTreeMap<String, Vec<u8>>,
}

impl PreloadedMount {
    /// Validates all names and builds a mount atomically. Duplicate files and file/directory
    /// collisions are refused; names must already be normalized relative VFS paths.
    pub fn new(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> io::Result<Self> {
        let mut result = Self::default();
        for (name, bytes) in files {
            let path = VfsPath::parse(&format!("assets://{name}"))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            if path.mount() != MountPoint::Assets
                || path.relative() != name
                || name.is_empty()
                || result.files.contains_key(&name)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid or duplicate preload name",
                ));
            }
            result.files.insert(name, bytes);
        }
        for name in result.files.keys() {
            for (index, _) in name.match_indices('/') {
                if result.files.contains_key(&name[..index]) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "preload file/directory collision",
                    ));
                }
            }
        }
        Ok(result)
    }
}

impl VfsMount for PreloadedMount {
    fn read(&self, relative: &str) -> io::Result<Vec<u8>> {
        let _span = tracing::trace_span!("vfs_preloaded_read", path = relative).entered();
        self.files
            .get(relative)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn open(&self, relative: &str) -> io::Result<Box<dyn VfsReader>> {
        Ok(Box::new(Cursor::new(self.read(relative)?)))
    }

    fn exists(&self, relative: &str) -> bool {
        let _span = tracing::trace_span!("vfs_preloaded_exists", path = relative).entered();
        relative.is_empty()
            || self.files.contains_key(relative)
            || self
                .files
                .keys()
                .any(|name| name.starts_with(&format!("{relative}/")))
    }

    fn list_dir(&self, relative: &str) -> io::Result<Vec<VfsDirEntry>> {
        let _span = tracing::trace_span!("vfs_preloaded_list", path = relative).entered();
        if self.files.contains_key(relative) {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        if !self.exists(relative) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let prefix = if relative.is_empty() {
            String::new()
        } else {
            format!("{relative}/")
        };
        let mut entries = BTreeMap::new();
        for name in self.files.keys().filter_map(|name| name.strip_prefix(&prefix)) {
            let (name, is_dir) = name
                .split_once('/')
                .map_or((name, false), |(head, _)| (head, true));
            entries.insert(name.to_owned(), is_dir);
        }
        Ok(entries
            .into_iter()
            .map(|(name, is_dir)| VfsDirEntry { name, is_dir })
            .collect())
    }

    fn describe(&self) -> String {
        format!("preloaded: {} files", self.files.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::Vfs;
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn validates_names_and_directory_collisions_before_publishing() {
        for names in [
            vec!["../escape"],
            vec!["a", "a"],
            vec!["a", "a/b"],
            vec!["a/./b"],
            vec![""],
        ] {
            assert!(PreloadedMount::new(names.into_iter().map(|name| (name.into(), vec![]))).is_err());
        }
    }

    #[test]
    fn real_vfs_reads_seeks_lists_and_refuses_writes() -> Result<(), Box<dyn std::error::Error>> {
        let mount = PreloadedMount::new([("dir/a.bin".into(), vec![1, 2, 3]), ("z.bin".into(), vec![4])])?;
        assert_eq!(
            mount.list_dir("")?,
            vec![
                VfsDirEntry {
                    name: "dir".into(),
                    is_dir: true
                },
                VfsDirEntry {
                    name: "z.bin".into(),
                    is_dir: false
                }
            ]
        );
        assert_eq!(
            mount.list_dir("dir/a.bin").err().map(|e| e.kind()),
            Some(io::ErrorKind::NotADirectory)
        );
        let mut stream = mount.open("dir/a.bin")?;
        stream.seek(SeekFrom::Start(1))?;
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes)?;
        assert_eq!(bytes, [2, 3]);
        assert_eq!(
            mount.write_atomic("x", b"x").err().map(|e| e.kind()),
            Some(io::ErrorKind::ReadOnlyFilesystem)
        );
        let mut vfs = Vfs::new();
        vfs.mount(MountPoint::Assets, mount);
        assert_eq!(
            vfs.read_sync(&VfsPath::parse("assets://dir/a.bin")?)?[..],
            [1, 2, 3]
        );
        Ok(())
    }
}
