// SPDX-License-Identifier: MPL-2.0
//! Opt-in loopback cooked-cache serving for dev launches (ADR-11360).
//!
//! The transient protocol is one bounded ASCII request (`token name\n`), followed by a
//! big-endian u64 byte length and the bytes. `u64::MAX` means refused. Names are either
//! `manifest` or a canonical asset id; no caller-controlled filesystem path is accepted.

use std::io::{self, BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{AssetId, AssetManifest, cooked_file_name};
use regia_app::prelude::*;

/// Largest manifest or cooked file served by a dev host (256 MiB).
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

/// A dev cache source, installed before the asset plugin for an opted-in dev launch.
#[derive(Resource, Clone)]
pub enum DevSource {
    /// Read the local cooked cache.
    Local(PathBuf),
    /// Read the editor's cache through a token-checked loopback connection.
    Remote(RemoteCache),
}

/// A loopback endpoint. The capability token is never included in debug output.
#[derive(Clone)]
pub struct RemoteCache {
    port: u16,
    token: String,
}

impl RemoteCache {
    /// Constructs a device endpoint for an adb reverse mapping.
    ///
    /// # Errors
    /// A privileged port or a token outside 32..=128 lowercase hex digits.
    pub fn new(port: u16, token: String) -> io::Result<Self> {
        if port < 1024 || !valid_token(&token) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid dev cache endpoint",
            ));
        }
        Ok(Self { port, token })
    }

    /// The loopback port, for the launch's adb reverse mapping.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Loads the host manifest without persisting it into the device's local cache.
    ///
    /// # Errors
    /// Connection, refusal, bounded-read or manifest decoding errors.
    pub fn manifest(&self) -> io::Result<AssetManifest> {
        AssetManifest::from_postcard(&self.fetch("manifest")?).map_err(io::Error::other)
    }

    /// Loads one cooked id from the current host cache.
    ///
    /// # Errors
    /// Connection, refusal or bounded-read errors.
    pub fn read(&self, id: AssetId) -> io::Result<Vec<u8>> {
        self.fetch(&id.to_string())
    }

    fn fetch(&self, name: &str) -> io::Result<Vec<u8>> {
        let _span = tracing::info_span!("dev_cache_fetch", name).entered();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        writeln!(stream, "{} {name}", self.token)?;
        let mut len = [0; 8];
        stream.read_exact(&mut len)?;
        let len = u64::from_be_bytes(len);
        if len > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dev cache request refused or too large",
            ));
        }
        let mut bytes = vec![0; len as usize];
        stream.read_exact(&mut bytes)?;
        crate::load_stats::note_payload(bytes.len());
        Ok(bytes)
    }
}

fn valid_token(token: &str) -> bool {
    (32..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A launch-owned read-only server. Dropping it stops listening, wakes and joins its worker.
pub struct CacheHost {
    remote: RemoteCache,
    stop: Arc<AtomicBool>,
    /// Unix: a second descriptor of the listening socket. Tearing down its listen state
    /// (`shutdown` on Linux/Android, `disconnectx` on macOS) stops accepting for every copy of the
    /// descriptor, including one a child forked by another thread holds until its `exec` closes
    /// it; closing our own descriptor alone would leave the port accepting for that window
    /// (ADR-11360).
    #[cfg(unix)]
    closer: Option<TcpListener>,
    worker: Option<JoinHandle<()>>,
}

impl CacheHost {
    /// Serves only `cache`'s manifest and cooked ids on an ephemeral IPv4 loopback port.
    ///
    /// # Errors
    /// Invalid token, missing cache, socket setup or worker creation failure.
    pub fn start(cache: &Path, token: String) -> io::Result<Self> {
        if !valid_token(&token) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid dev cache token",
            ));
        }
        let root = cache.canonicalize()?;
        Self::serve_on(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?, root, token)
    }

    /// Serves canonical `root` on `listener` (its own function so a test can keep a second
    /// descriptor of the socket, as a concurrently forked child would).
    fn serve_on(listener: TcpListener, root: PathBuf, token: String) -> io::Result<Self> {
        let remote = RemoteCache::new(listener.local_addr()?.port(), token.clone())?;
        #[cfg(unix)]
        let closer = Some(listener.try_clone()?);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("dev-cache-host".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    match stream {
                        Ok(mut stream) => {
                            if let Err(error) = serve(&mut stream, &root, &token) {
                                tracing::debug!(target: "regia_asset", %error, "dev cache request ended");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(target: "regia_asset", %error, "dev cache listener ended");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            remote,
            stop,
            #[cfg(unix)]
            closer,
            worker: Some(worker),
        })
    }

    /// The client endpoint; its port is also the host side of the adb reverse mapping.
    #[must_use]
    pub fn remote(&self) -> RemoteCache {
        self.remote.clone()
    }
}

impl Drop for CacheHost {
    fn drop(&mut self) {
        tracing::debug!(target: "regia_asset", port = self.remote.port, "joining dev cache host");
        self.stop.store(true, Ordering::Release);
        // Unix: tear down the listening socket for every descriptor copy (`shutdown` on Linux and
        // Android, `disconnectx` on macOS) and wake any blocked `accept`. The wake-up connection
        // below covers non-Unix platforms (Windows) and any fallback.
        #[cfg(unix)]
        if let Some(closer) = self.closer.take() {
            let _ = regia_platform::child_bind::shutdown_listener(&closer);
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.remote.port));
        let _ = TcpStream::connect_timeout(&addr, TIMEOUT);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        tracing::debug!(target: "regia_asset", port = self.remote.port, "dev cache host joined");
    }
}

fn serve(stream: &mut TcpStream, root: &Path, token: &str) -> io::Result<()> {
    let _span = tracing::info_span!("dev_cache_serve").entered();
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut request = String::new();
    io::BufReader::new((&mut *stream).take(200)).read_line(&mut request)?;
    let result = (|| {
        let (given, name) = request.strip_suffix('\n')?.split_once(' ')?;
        if given != token {
            return None;
        }
        let file = if name == "manifest" {
            "asset_manifest.bin".to_owned()
        } else {
            let id: AssetId = name.parse().ok()?;
            if id.to_string() != name {
                return None;
            }
            cooked_file_name(id)
        };
        let path = root.join(file).canonicalize().ok()?;
        if path.parent()? != root {
            return None;
        }
        if !std::fs::metadata(&path).ok()?.is_file() {
            return None;
        }
        let file = std::fs::File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let len = metadata.len();
        (len <= MAX_BYTES).then_some((file, len))
    })();
    match result {
        Some((file, len)) => {
            stream.write_all(&len.to_be_bytes())?;
            io::copy(&mut file.take(len), stream)?;
        }
        None => stream.write_all(&u64::MAX.to_be_bytes())?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (ADR-11360): a child forked by another thread holds a copy of every
    /// descriptor until its `exec`. Dropping the host must stop the port accepting even while
    /// such a copy is alive, or Stop returns with the cache still reachable.
    #[cfg(unix)]
    #[test]
    fn cache_host_drop_stops_listening_while_a_descriptor_copy_lives() -> io::Result<()> {
        let root = regia_test_utils::unique_temp_dir("dev-cache-shared-fd");
        std::fs::create_dir_all(&root)?;
        AssetManifest::default()
            .write_to_cache(&root)
            .map_err(io::Error::other)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let forked_copy = listener.try_clone()?;
        let host = CacheHost::serve_on(listener, root.canonicalize()?, "a".repeat(64))?;
        let remote = host.remote();
        assert!(remote.manifest()?.entries.is_empty());
        drop(host);
        // FreeBSD has no call that stops a listener for every descriptor copy: there the kernel still
        // completes the handshake, and the check is that nothing answers on that connection.
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let copies_keep_listening = regia_platform::child_bind::shutdown_listener(&probe)
            .is_err_and(|error| error.kind() == io::ErrorKind::Unsupported);
        if copies_keep_listening {
            assert!(remote.manifest().is_err(), "a dropped host serves no manifest");
        } else {
            assert!(
                TcpStream::connect((Ipv4Addr::LOCALHOST, remote.port())).is_err(),
                "a live descriptor copy does not keep a dropped host accepting"
            );
        }
        drop(forked_copy);
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn cache_host_drop_closes_listener_before_returning() -> io::Result<()> {
        let root = regia_test_utils::unique_temp_dir("dev-cache-shutdown");
        std::fs::create_dir_all(&root)?;
        AssetManifest::default()
            .write_to_cache(&root)
            .map_err(io::Error::other)?;
        let host = CacheHost::start(&root, "a".repeat(64))?;
        let remote = host.remote();
        assert!(remote.manifest()?.entries.is_empty());
        drop(host);
        assert!(
            TcpStream::connect((Ipv4Addr::LOCALHOST, remote.port())).is_err(),
            "joining the worker also closes its listener"
        );
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn remote_server_and_payload_reader_ignore_stale_local_cache_and_preserve_pushes() -> io::Result<()> {
        use crate::{AssetServer, AssetServerSettings, ManifestEntry};
        let root = regia_test_utils::unique_temp_dir("dev-source-readers");
        let host_cache = root.join("host");
        let settings = AssetServerSettings {
            project_root: root.join("device"),
            platform: "android".into(),
            content_dir: Some(root.join("old-extracted-content")),
        };
        let local = crate::cooked_cache_dir(&settings.project_root, &settings.platform);
        std::fs::create_dir_all(&host_cache)?;
        std::fs::create_dir_all(&local)?;
        // A broken manifest in a previous install must not prevent a remote open.
        std::fs::write(local.join("asset_manifest.bin"), b"stale")?;
        let id = AssetId::new_random();
        let filename = cooked_file_name(id);
        std::fs::write(host_cache.join(&filename), b"host")?;
        std::fs::write(local.join(&filename), b"stale local")?;
        AssetManifest {
            entries: vec![ManifestEntry {
                path: "remote.bin".into(),
                id,
                type_path: "bytes".into(),
            }],
        }
        .write_to_cache(&host_cache)
        .map_err(io::Error::other)?;
        let host = CacheHost::start(&host_cache, "a".repeat(64))?;
        let mut server = AssetServer::open_with_source(settings, DevSource::Remote(host.remote()))
            .map_err(io::Error::other)?;
        assert_eq!(server.id_for_path("remote.bin"), Some(id));
        assert_eq!(server.read_cooked(id).map_err(io::Error::other)?.0, b"host");
        let reader = server.payload_reader();
        assert_eq!(&*reader.read(id).map_err(io::Error::other)?.0, b"host");
        server.accept_push(id, b"pushed").map_err(io::Error::other)?;
        assert_eq!(server.read_cooked(id).map_err(io::Error::other)?.0, b"pushed");
        assert_eq!(&*reader.read(id).map_err(io::Error::other)?.0, b"pushed");
        let missing = AssetId::new_random();
        std::fs::write(local.join(cooked_file_name(missing)), b"stale")?;
        assert!(reader.read(missing).is_err(), "no fallback to an older install");
        std::fs::write(host_cache.join(cooked_file_name(missing)), b"remote only")?;
        assert_eq!(
            &*reader.read(missing).map_err(io::Error::other)?.0,
            b"remote only"
        );
        drop(host);
        assert!(
            reader.read(missing).is_err(),
            "disconnect never serves the stale local bytes"
        );
        assert!(
            server.read_cooked(missing).is_err(),
            "typed and worker paths both refuse fallback"
        );
        assert_eq!(server.read_cooked(id).map_err(io::Error::other)?.0, b"pushed");
        assert_eq!(&*reader.read(id).map_err(io::Error::other)?.0, b"pushed");
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn remote_reads_current_ids_and_refuses_tokens_paths_and_symlinks() -> io::Result<()> {
        let root = regia_test_utils::unique_temp_dir("dev-cache-host");
        std::fs::create_dir_all(&root)?;
        let id = AssetId::new_random();
        let path = root.join(cooked_file_name(id));
        std::fs::write(&path, b"old")?;
        AssetManifest::default()
            .write_to_cache(&root)
            .map_err(io::Error::other)?;
        let host = CacheHost::start(&root, "a".repeat(64))?;
        let remote = host.remote();
        assert_eq!(remote.read(id)?, b"old");
        std::fs::write(root.join("change.tmp"), b"new")?;
        std::fs::rename(root.join("change.tmp"), &path)?;
        assert_eq!(remote.read(id)?, b"new");
        assert!(remote.manifest()?.entries.is_empty());
        assert!(remote.fetch("../asset_manifest.bin").is_err());
        assert!(remote.fetch("asset_manifest.bin").is_err());
        assert!(RemoteCache::new(remote.port(), "b".repeat(64))?.read(id).is_err());
        assert!(remote.read(AssetId::new_random()).is_err());
        let oversized = AssetId::new_random();
        let oversized_path = root.join(cooked_file_name(oversized));
        std::fs::File::create(&oversized_path)?.set_len(MAX_BYTES + 1)?;
        assert!(
            remote.read(oversized).is_err(),
            "size refused before allocating a response"
        );
        std::fs::remove_file(oversized_path)?;
        #[cfg(unix)]
        {
            let outside = root.with_extension("outside");
            std::fs::write(&outside, b"private")?;
            std::fs::remove_file(&path)?;
            std::os::unix::fs::symlink(&outside, &path)?;
            assert!(remote.read(id).is_err());
            std::fs::remove_file(outside)?;
        }
        drop(host);
        std::fs::remove_dir_all(root)
    }
}
