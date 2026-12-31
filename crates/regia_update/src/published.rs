// SPDX-License-Identifier: MPL-2.0
//! Release files published under their own digest (ADR-16852).
//!
//! A published file is named after its content: `<SHA-256 in 64 lowercase hex digits><extension>`
//! ([`object_name`]). Such a file never changes under its name, so a cache can keep it for ever and a half-replaced
//! release cannot exist: a new release is new files plus one new signed list. The list is the signed `SHA256SUMS`
//! ([`crate::sums`]); it maps each readable name to its digest and so to its published name.
//!
//! Two rules hold wherever a name is a digest:
//!
//! - a list that gives a digest-shaped name another digest is refused ([`files`]), even though its signature is good;
//! - a file whose content is not the digest in its name is refused ([`check_object`], [`check_folder`]).
//!
//! The way a site lays these files out (which folder, which URL) is provisional until the site side is built.

use std::fs::File;
use std::path::{Path, PathBuf};

use crate::fetch::{FetchError, Http};
use crate::sums::{self, MAX_SIGNATURE, MAX_SUMS, SIGNATURE_FILE, SUMS_FILE, SignedSums, Signer, SumsError};
use crate::{digest, hex};

/// Hex digits of a SHA-256.
const DIGITS: usize = 64;
/// Longest extension kept in a published name, in bytes and without the dot.
const MAX_EXTENSION: usize = 10;

/// Why a published list or file was refused. [`PublishError::code`] is a stable machine code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishError {
    /// The signed list itself was refused.
    Sums(SumsError),
    /// A name that is a digest names other content: the file, the digest in the name and the actual digest.
    NameNotDigest {
        /// The file name.
        name: String,
        /// The SHA-256 of the content, or the one the signed list gives, in lowercase hex.
        actual: String,
    },
    /// The host has no signed list at this address.
    NotPublished(String),
    /// The signed list could not be fetched.
    Fetch(FetchError),
    /// A file could not be read.
    Io(String),
}

impl PublishError {
    /// Stable machine code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Sums(err) => err.code(),
            Self::NameNotDigest { .. } => "name_not_digest",
            Self::NotPublished(_) => "not_published",
            Self::Fetch(_) => "list_unreachable",
            Self::Io(_) => "io",
        }
    }
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sums(err) => err.fmt(f),
            Self::NameNotDigest { name, actual } => write!(
                f,
                "{name} is named after a SHA-256 its content does not have (it has {actual})"
            ),
            Self::NotPublished(url) => write!(f, "no signed release list is published at {url}"),
            Self::Fetch(err) => write!(f, "the signed release list could not be fetched: {err}"),
            Self::Io(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for PublishError {}

impl From<SumsError> for PublishError {
    fn from(err: SumsError) -> Self {
        Self::Sums(err)
    }
}

/// The extension a published name keeps, with its dot: `.tar.gz` whole, otherwise the last extension when it is one
/// to ten ASCII letters or digits, otherwise nothing.
fn extension(name: &str) -> &str {
    const TAR_GZ: &str = ".tar.gz";
    if let Some(at) = name.len().checked_sub(TAR_GZ.len())
        && at > 0
        && name.get(at..) == Some(TAR_GZ)
    {
        return TAR_GZ;
    }
    match name.rfind('.') {
        Some(at) if at > 0 => {
            let ext = &name[at + 1..];
            let plain = (1..=MAX_EXTENSION).contains(&ext.len())
                && ext.bytes().all(|byte| byte.is_ascii_alphanumeric());
            if plain { &name[at..] } else { "" }
        }
        _ => "",
    }
}

/// The name a file is published under: its SHA-256 in lowercase hex, then the extension of its readable `name`.
#[must_use]
pub fn object_name(name: &str, sha256: &[u8; 32]) -> String {
    format!("{}{}", hex::encode(sha256), extension(name))
}

/// The digest `name` claims, when it is a digest name: 64 hex digits, then nothing or an extension. `None` for a
/// readable name.
#[must_use]
pub fn named_digest(name: &str) -> Option<[u8; 32]> {
    let (digits, rest) = name.split_at_checked(DIGITS)?;
    let claims =
        digits.bytes().all(|byte| byte.is_ascii_hexdigit()) && (rest.is_empty() || rest.starts_with('.'));
    claims.then(|| hex::decode::<32>(digits)).flatten()
}

/// One file of a signed list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedFile {
    /// The name in the list.
    pub name: String,
    /// The name the file is published under ([`object_name`]).
    pub object: String,
    /// The signed SHA-256.
    pub sha256: [u8; 32],
}

/// The files of a signed list with their published names.
///
/// # Errors
/// [`PublishError::NameNotDigest`] when a listed name is itself a digest and the list gives it another one.
pub fn files(signed: &SignedSums) -> Result<Vec<PublishedFile>, PublishError> {
    signed
        .entries()
        .iter()
        .map(|entry| {
            if named_digest(&entry.name).is_some_and(|claimed| claimed != entry.sha256) {
                return Err(PublishError::NameNotDigest {
                    name: entry.name.clone(),
                    actual: hex::encode(&entry.sha256),
                });
            }
            Ok(PublishedFile {
                name: entry.name.clone(),
                object: object_name(&entry.name, &entry.sha256),
                sha256: entry.sha256,
            })
        })
        .collect()
}

/// Verifies a list's signature, parses it and applies the digest-name rule.
///
/// # Errors
/// Any [`sums::verify`] error and [`PublishError::NameNotDigest`].
pub fn open_list(sums: &[u8], signature: Vec<u8>, signers: &[Signer]) -> Result<SignedSums, PublishError> {
    let signature = String::from_utf8(signature)
        .map_err(|_| SumsError::BadSignatureFile(format!("{SIGNATURE_FILE} is not UTF-8")))?;
    let signed = sums::verify(sums, &signature, signers)?;
    files(&signed)?;
    Ok(signed)
}

/// Reads and verifies the signed list in the folder `dir` ([`open_list`]).
///
/// # Errors
/// A missing or oversized `SHA256SUMS` or `SHA256SUMS.minisig`, and any [`open_list`] error.
pub fn read_list(dir: &Path, signers: &[Signer]) -> Result<SignedSums, PublishError> {
    let sums_bytes = sums::read_capped(&dir.join(SUMS_FILE), MAX_SUMS, SumsError::BadSums)?;
    let signature = sums::read_capped(
        &dir.join(SIGNATURE_FILE),
        MAX_SIGNATURE,
        SumsError::BadSignatureFile,
    )?;
    open_list(&sums_bytes, signature, signers)
}

/// Fetches and verifies the signed list below `base`: `<base>/SHA256SUMS` and `<base>/SHA256SUMS.minisig`
/// ([`open_list`]). Nothing but these two small files is requested. This blocks: run it on a thread of its own.
///
/// The two files are separate requests, so a list replaced between them fails as [`SumsError::BadSignature`];
/// asking again gets the matching pair.
///
/// # Errors
/// [`PublishError::NotPublished`] when either file is absent, [`PublishError::Fetch`] for a network failure, a web
/// page instead of a file or a file over its size cap, and any [`open_list`] error.
pub fn fetch_list(http: &Http, base: &str, signers: &[Signer]) -> Result<SignedSums, PublishError> {
    let base = base.trim_end_matches('/');
    let get = |file: &str, cap: u64| {
        let url = format!("{base}/{file}");
        http.get_small(&url, &[], None, cap)
            .map_err(PublishError::Fetch)?
            .ok_or(PublishError::NotPublished(url))
    };
    let sums_bytes = get(SUMS_FILE, MAX_SUMS)?;
    let signature = get(SIGNATURE_FILE, MAX_SIGNATURE)?;
    open_list(&sums_bytes, signature, signers)
}

/// Where a listed file is in the folder `dir`: under its published name when that exists, otherwise under its
/// readable name.
#[must_use]
pub fn locate(dir: &Path, file: &PublishedFile) -> PathBuf {
    let object = dir.join(&file.object);
    if object.is_file() {
        object
    } else {
        dir.join(&file.name)
    }
}

/// Checks that the content of `path` is the digest its file name claims, and returns that digest. A readable name
/// claims nothing and is refused too: this is the check for a store in which every name is a digest.
///
/// # Errors
/// [`PublishError::NameNotDigest`] and [`PublishError::Io`].
pub fn check_object(path: &Path) -> Result<[u8; 32], PublishError> {
    let io = |err: std::io::Error| PublishError::Io(format!("cannot read {}: {err}", path.display()));
    let (actual, _) = digest::sha256_reader(File::open(path).map_err(io)?).map_err(io)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if named_digest(&name) == Some(actual) {
        Ok(actual)
    } else {
        Err(PublishError::NameNotDigest {
            name,
            actual: hex::encode(&actual),
        })
    }
}

/// How one listed file stands in a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
    /// Present with the signed content.
    Ok,
    /// Not in the folder.
    Missing,
    /// Present under its published name with other content.
    NameNotDigest,
    /// Present under its readable name with other content.
    HashMismatch,
    /// Present but not readable.
    Unreadable,
}

impl FileState {
    /// Stable machine code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::NameNotDigest => "name_not_digest",
            Self::HashMismatch => "hash_mismatch",
            Self::Unreadable => "io",
        }
    }
}

/// Checks every file of a signed list in the folder `dir` ([`locate`]), in list order. Nothing is written.
///
/// # Errors
/// [`PublishError::NameNotDigest`] from the list itself ([`files`]); a bad file is a [`FileState`], not an error.
pub fn check_folder(
    dir: &Path,
    signed: &SignedSums,
) -> Result<Vec<(PublishedFile, FileState)>, PublishError> {
    let listed = files(signed)?;
    Ok(listed
        .into_iter()
        .map(|file| {
            let path = locate(dir, &file);
            let state = if std::fs::symlink_metadata(&path).is_err() {
                FileState::Missing
            } else {
                match File::open(&path).and_then(digest::sha256_reader) {
                    Ok((actual, _)) if actual == file.sha256 => FileState::Ok,
                    Ok(_) if path.ends_with(&file.object) => FileState::NameNotDigest,
                    Ok(_) => FileState::HashMismatch,
                    Err(_) => FileState::Unreadable,
                }
            };
            (file, state)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sums::test_signer::TestSigner;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "regia-update-published-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
            Self(dir)
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.0.join(name), bytes).unwrap_or_else(|err| panic!("{err}"));
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn signer() -> (TestSigner, Vec<Signer>) {
        let key = TestSigner::new([5; 32], *b"publishK");
        let signer = Signer::parse(&key.public_key()).unwrap_or_else(|err| panic!("{err}"));
        (key, vec![signer])
    }

    fn line(name: &str, content: &[u8]) -> String {
        format!("{}  {name}\n", hex::encode(&digest::sha256(content)))
    }

    fn open(text: &str) -> Result<SignedSums, PublishError> {
        let (key, signers) = signer();
        open_list(
            text.as_bytes(),
            key.sign(text.as_bytes(), "t").into_bytes(),
            &signers,
        )
    }

    #[test]
    fn a_published_name_is_the_digest_and_the_extension() {
        let sum = digest::sha256(b"abc");
        let digits = hex::encode(&sum);
        for (name, ext) in [
            ("regia-v1.2.3-linux-x86_64.tar.gz", ".tar.gz"),
            ("regia-v1.2.3-windows-x64.zip", ".zip"),
            ("regia-v1.2.3.dmg", ".dmg"),
            ("LICENSE", ""),
            (".hidden", ""),
            (".tar.gz", ".gz"),
            ("notes.not an extension", ""),
        ] {
            let object = object_name(name, &sum);
            assert_eq!(object, format!("{digits}{ext}"), "{name}");
            assert_eq!(named_digest(&object), Some(sum), "{name}");
            assert_eq!(named_digest(name), None, "{name}");
        }
        assert_eq!(
            named_digest(&format!("{digits}0.zip")),
            None,
            "65 digits is a readable name"
        );
        assert_eq!(named_digest(&digits[..63]), None);
    }

    #[test]
    fn a_signed_list_cannot_give_a_digest_name_another_digest() {
        let good = object_name("a.zip", &digest::sha256(b"one"));
        assert!(open(&line(&good, b"one")).is_ok());
        let err = open(&line(&good, b"two")).err();
        assert_eq!(err.as_ref().map(PublishError::code), Some("name_not_digest"));
    }

    #[test]
    fn a_file_whose_name_is_not_its_digest_is_refused() {
        let scratch = Scratch::new("object");
        let object = object_name("a.zip", &digest::sha256(b"one"));
        scratch.write(&object, b"one");
        assert_eq!(check_object(&scratch.0.join(&object)), Ok(digest::sha256(b"one")));
        scratch.write(&object, b"two");
        scratch.write("readable.zip", b"one");
        for name in [object.as_str(), "readable.zip"] {
            let err = check_object(&scratch.0.join(name)).err();
            assert_eq!(
                err.as_ref().map(PublishError::code),
                Some("name_not_digest"),
                "{name}"
            );
        }
        let err = check_object(&scratch.0.join("absent")).err();
        assert_eq!(err.as_ref().map(PublishError::code), Some("io"));
    }

    #[test]
    fn a_folder_is_checked_under_both_names() {
        let scratch = Scratch::new("folder");
        let text = [
            line("by-digest.zip", b"1"),
            line("by-name.zip", b"2"),
            line("absent.zip", b"3"),
            line("bad-digest.zip", b"4"),
            line("bad-name.zip", b"5"),
        ]
        .concat();
        let signed = open(&text).unwrap_or_else(|err| panic!("{err}"));
        scratch.write(&object_name("by-digest.zip", &digest::sha256(b"1")), b"1");
        scratch.write("by-name.zip", b"2");
        scratch.write(&object_name("bad-digest.zip", &digest::sha256(b"4")), b"x");
        scratch.write("bad-name.zip", b"x");
        let states: Vec<&str> = check_folder(&scratch.0, &signed)
            .unwrap_or_else(|err| panic!("{err}"))
            .iter()
            .map(|(_, state)| state.code())
            .collect();
        assert_eq!(
            states,
            ["ok", "ok", "missing", "name_not_digest", "hash_mismatch"]
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn the_list_is_fetched_and_verified_before_it_is_used() {
        use crate::fetch::Checker;
        use crate::test_server::TestServer;

        let (key, signers) = signer();
        let text = line("regia.zip", b"one");
        let server = TestServer::start().unwrap_or_else(|err| panic!("{err}"));
        let http = Checker::new(std::time::Duration::from_secs(10)).http();
        let base = server.url("/api/updates/");
        let code = |result: Result<SignedSums, PublishError>| result.err().map(|err| err.code());

        assert_eq!(code(fetch_list(&http, &base, &signers)), Some("not_published"));
        server.put("/api/updates/SHA256SUMS", text.clone().into_bytes());
        assert_eq!(code(fetch_list(&http, &base, &signers)), Some("not_published"));
        let signature = key.sign(text.as_bytes(), "t").into_bytes();
        server.put("/api/updates/SHA256SUMS.minisig", signature);
        let signed = fetch_list(&http, &base, &signers).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(signed.sha256("regia.zip"), Some(digest::sha256(b"one")));

        server.put("/api/updates/SHA256SUMS", line("regia.zip", b"two").into_bytes());
        assert_eq!(code(fetch_list(&http, &base, &signers)), Some("bad_signature"));
        let stranger = TestSigner::new([6; 32], *b"strangeK").public_key();
        let stranger = [Signer::parse(&stranger).unwrap_or_else(|err| panic!("{err}"))];
        assert_eq!(code(fetch_list(&http, &base, &stranger)), Some("wrong_signer"));
        server.put_typed(
            "/api/updates/SHA256SUMS",
            "text/html",
            b"<html>log in</html>".to_vec(),
        );
        assert_eq!(code(fetch_list(&http, &base, &signers)), Some("list_unreachable"));
    }
}
