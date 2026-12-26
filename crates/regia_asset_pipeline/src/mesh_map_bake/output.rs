// SPDX-License-Identifier: MPL-2.0
//! Where finished map rows go: memory, files, or nowhere.
//!
//! Files are written row by row into a temporary file next to the target and renamed when the
//! whole bake is done, so a stopped bake leaves the earlier maps in place.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::{
    BakeError, BakeImage, BakeSettings, ERR_FAILED, ERR_IO, MBK1_MAGIC, MapFormat, MapKind, check_mbk_shape,
};

/// Receiver of finished rows.
pub(crate) trait MapSink {
    /// The next rows of map `map` (an index into [`BakeSettings::maps`]), tightly packed.
    fn rows(&mut self, map: usize, bytes: &[u8]) -> Result<(), BakeError>;
}

/// Drops the rows. The bake still reports its coverage, misses and ranges.
pub(crate) struct NullSink;

impl MapSink for NullSink {
    fn rows(&mut self, _map: usize, _bytes: &[u8]) -> Result<(), BakeError> {
        Ok(())
    }
}

/// Collects whole images.
pub(crate) struct MemorySink {
    pub images: Vec<BakeImage>,
}

impl MemorySink {
    pub(crate) fn new(settings: &BakeSettings) -> Self {
        Self {
            images: settings
                .maps
                .iter()
                .map(|kind| BakeImage {
                    kind: *kind,
                    width: settings.resolution,
                    height: settings.resolution,
                    channels: kind.channels(),
                    format: settings.format,
                    bytes: Vec::new(),
                })
                .collect(),
        }
    }
}

impl MapSink for MemorySink {
    fn rows(&mut self, map: usize, bytes: &[u8]) -> Result<(), BakeError> {
        self.images[map].bytes.extend_from_slice(bytes);
        Ok(())
    }
}

/// One finished map file.
pub(crate) struct WrittenMap {
    pub kind: MapKind,
    /// File name inside the output directory.
    pub name: String,
    pub path: PathBuf,
    /// BLAKE3 of the file, lowercase hex.
    pub hash: String,
}

/// Writes one file per map.
pub(crate) struct FileSink {
    writers: Vec<MapWriter>,
}

impl FileSink {
    pub(crate) fn new(dir: &Path, settings: &BakeSettings) -> Result<Self, BakeError> {
        let res = settings.resolution;
        let writers = settings
            .maps
            .iter()
            .map(|kind| MapWriter::new(dir, *kind, res, res, settings.format))
            .collect::<Result<_, _>>()?;
        Ok(Self { writers })
    }

    /// Close every file, then move them all to their final names.
    pub(crate) fn finish(self) -> Result<Vec<WrittenMap>, BakeError> {
        let closed = self
            .writers
            .into_iter()
            .map(MapWriter::close)
            .collect::<Result<Vec<_>, _>>()?;
        closed.into_iter().map(ClosedMap::publish).collect()
    }
}

impl MapSink for FileSink {
    fn rows(&mut self, map: usize, bytes: &[u8]) -> Result<(), BakeError> {
        self.writers[map].rows(bytes)
    }
}

/// Write images that are already in memory. The files equal those of a [`FileSink`].
pub(crate) fn write_images(dir: &Path, images: &[BakeImage]) -> Result<Vec<WrittenMap>, BakeError> {
    let mut closed = Vec::new();
    for image in images {
        let mut writer = MapWriter::new(dir, image.kind, image.width, image.height, image.format)?;
        writer.rows(&image.bytes)?;
        closed.push(writer.close()?);
    }
    closed.into_iter().map(ClosedMap::publish).collect()
}

/// Streaming writer of one map: RGBA8 PNG for unorm8, `MBK1` otherwise.
struct MapWriter {
    kind: MapKind,
    name: String,
    out: TempFile,
    /// `None` for `MBK1`, whose rows go straight to the file.
    png: Option<png::StreamWriter<'static, TempFile>>,
    /// Sample bytes that have not arrived yet.
    missing: usize,
}

impl MapWriter {
    fn new(dir: &Path, kind: MapKind, width: u32, height: u32, format: MapFormat) -> Result<Self, BakeError> {
        let (extension, sample) = match format {
            MapFormat::Unorm8 => ("png", 1),
            MapFormat::Unorm16 => ("mbk", 2),
            MapFormat::Float => ("mbk", 4),
        };
        let name = format!("{}.{extension}", kind.as_str());
        let missing = width as usize * height as usize * kind.channels() * sample;
        let channels = kind.channels() as u32;
        let mut out = TempFile::create(dir.join(&name))?;
        let png = if format == MapFormat::Unorm8 {
            let mut encoder = png::Encoder::new(out.clone(), width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let writer = encoder
                .write_header()
                .and_then(png::Writer::into_stream_writer)
                .map_err(|e| out.png_error(&e))?;
            Some(writer)
        } else {
            check_mbk_shape(width, height, channels, missing)?;
            out.put(&MBK1_MAGIC)?;
            for word in [width, height, channels] {
                out.put(&word.to_le_bytes())?;
            }
            None
        };
        Ok(Self {
            kind,
            name,
            out,
            png,
            missing,
        })
    }

    fn rows(&mut self, bytes: &[u8]) -> Result<(), BakeError> {
        self.missing = self.missing.checked_sub(bytes.len()).ok_or_else(|| {
            BakeError::new(
                ERR_FAILED,
                format!("{} has more samples than its size", self.name),
            )
        })?;
        let Some(png) = &mut self.png else {
            return self.out.put(bytes);
        };
        let rgba = to_rgba(bytes, self.kind.channels());
        png.write_all(&rgba).map_err(|e| self.out.io_error(&e))
    }

    fn close(mut self) -> Result<ClosedMap, BakeError> {
        if self.missing > 0 {
            return Err(BakeError::new(
                ERR_FAILED,
                format!("{} misses {} sample bytes", self.name, self.missing),
            ));
        }
        if let Some(png) = self.png.take() {
            png.finish().map_err(|e| self.out.png_error(&e))?;
        }
        let hash = self.out.seal()?;
        Ok(ClosedMap {
            kind: self.kind,
            name: self.name,
            out: self.out,
            hash,
        })
    }
}

/// A complete map file under its temporary name.
struct ClosedMap {
    kind: MapKind,
    name: String,
    out: TempFile,
    hash: String,
}

impl ClosedMap {
    fn publish(self) -> Result<WrittenMap, BakeError> {
        let path = self.out.publish()?;
        Ok(WrittenMap {
            kind: self.kind,
            name: self.name,
            path,
            hash: self.hash,
        })
    }
}

struct TempState {
    path: PathBuf,
    tmp: PathBuf,
    file: Option<std::fs::File>,
    hash: blake3::Hasher,
    /// First write error. The PNG writer ends its file in `drop`, which cannot return one.
    failed: Option<String>,
    published: bool,
}

impl Drop for TempState {
    fn drop(&mut self) {
        if !self.published {
            self.file = None;
            // The bake already failed or was cancelled; a leftover temporary file is harmless.
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

/// A file under a temporary name that is removed unless it is published. Clones share the file.
#[derive(Clone)]
struct TempFile(Arc<Mutex<TempState>>);

impl TempFile {
    fn create(path: PathBuf) -> Result<Self, BakeError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| BakeError::new(ERR_IO, format!("create {}: {e}", parent.display())))?;
        }
        // Writers must not share a staging file or follow a preexisting link.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.{id}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp);
        let file = std::fs::File::create_new(&tmp)
            .map_err(|e| BakeError::new(ERR_IO, format!("create {}: {e}", tmp.display())))?;
        Ok(Self(Arc::new(Mutex::new(TempState {
            path,
            tmp,
            file: Some(file),
            hash: blake3::Hasher::new(),
            failed: None,
            published: false,
        }))))
    }

    fn state(&self) -> MutexGuard<'_, TempState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), BakeError> {
        self.write_all(bytes).map_err(|e| self.io_error(&e))
    }

    fn io_error(&self, error: &std::io::Error) -> BakeError {
        BakeError::new(ERR_IO, format!("write {}: {error}", self.state().tmp.display()))
    }

    fn png_error(&self, error: &png::EncodingError) -> BakeError {
        BakeError::new(ERR_IO, format!("write {}: {error}", self.state().tmp.display()))
    }

    /// Close the file and return the hash of its bytes.
    fn seal(&self) -> Result<String, BakeError> {
        let mut state = self.state();
        state.file = None;
        match &state.failed {
            Some(e) => Err(BakeError::new(
                ERR_IO,
                format!("write {}: {e}", state.tmp.display()),
            )),
            None => Ok(state.hash.finalize().to_hex().to_string()),
        }
    }

    fn publish(&self) -> Result<PathBuf, BakeError> {
        let mut state = self.state();
        std::fs::rename(&state.tmp, &state.path)
            .map_err(|e| BakeError::new(ERR_IO, format!("rename to {}: {e}", state.path.display())))?;
        state.published = true;
        Ok(state.path.clone())
    }
}

impl Write for TempFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut state = self.state();
        let Some(file) = &mut state.file else {
            return Err(std::io::Error::other("the file is closed"));
        };
        match file.write_all(bytes) {
            Ok(()) => {
                state.hash.update(bytes);
                Ok(bytes.len())
            }
            Err(e) => {
                state.failed.get_or_insert_with(|| e.to_string());
                Err(e)
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One channel becomes gray, a missing blue is `0` and a missing alpha is opaque.
fn to_rgba(bytes: &[u8], channels: usize) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bytes.len() / channels.max(1) * 4);
    for px in bytes.chunks_exact(channels.max(1)) {
        rgba.extend_from_slice(&match *px {
            [v] => [v, v, v, 255],
            [r, g] => [r, g, 0, 255],
            [r, g, b] => [r, g, b, 255],
            [r, g, b, a, ..] => [r, g, b, a],
            [] => [0, 0, 0, 255],
        });
    }
    rgba
}
/// Publish sidecars and reports with the same exclusive temporary-file policy as map data.
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), BakeError> {
    let mut file = TempFile::create(path.to_owned())?;
    file.put(bytes)?;
    file.seal()?;
    file.publish().map(|_| ())
}
