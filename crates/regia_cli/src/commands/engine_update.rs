// SPDX-License-Identifier: MPL-2.0
//! `regia update --from DIR`: update the engine's own binaries from a downloaded release folder, trusting only a
//! `SHA256SUMS` signed by a pinned release key (`regia_update::sums`, `regia_update::replace`, ADR-15344; spec 21
//! § 7).
//!
//! The order is fixed: the signature over `SHA256SUMS` is checked, then the archive's SHA-256 against its signed line,
//! and only then is the archive unpacked and the binaries swapped. `--verify-only` stops after the hash check and
//! writes nothing. The swap keeps the replaced binaries for `--rollback`; on Windows a binary that another process
//! holds open is scheduled and put in place by `--apply-pending` later, never written over.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use clap::Args;
use regia_update::manifest::ArchiveKind;
use regia_update::replace::{Outcome, Previous, ReplaceFile, Replacer};
use regia_update::sums::{self, SIGNATURE_FILE, SUMS_FILE, SignedSums, Signer, SumsError};
use regia_update::{digest, hex, unpack};
use serde_json::{Value, json};

/// The release keys this build trusts, as minisign public key lines (`RW...`), newest first; at most two during a
/// key rotation. Empty until the release owner pins a key (`book/user-guide/release-signing.md`); until then every
/// update needs `--trust-key`.
pub const PINNED_RELEASE_KEYS: &[&str] = &[];

/// The work folder inside the install folder: staging, the kept previous version and scheduled copies.
pub const WORK_DIR: &str = ".regia-update";

/// The engine binaries a release archive carries, without the platform's executable suffix.
const BINARIES: [&str; 2] = ["regia", "regia-editor"];

/// The longest `--trust-key` file read, in bytes (a minisign `.pub` file is about 120).
const MAX_KEY_FILE: u64 = 4096;

/// `regia update` flags for updating the engine itself (no subcommand).
#[derive(Debug, Args)]
pub struct EngineUpdateArgs {
    /// A folder holding a downloaded release: `SHA256SUMS`, `SHA256SUMS.minisig` and the archive.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["rollback", "apply_pending"])]
    pub from: Option<PathBuf>,
    /// Check the signature and the archive's hash, print the result, and change nothing.
    #[arg(long, default_value_t = false, requires = "from")]
    pub verify_only: bool,
    /// Trust this minisign public key (the `RW...` line or a `.pub` file) instead of the pinned ones; give it twice
    /// during a key rotation.
    #[arg(long, value_name = "KEY|FILE")]
    pub trust_key: Vec<String>,
    /// The archive to use, as named in `SHA256SUMS` (default: the one for this platform).
    #[arg(long, value_name = "NAME", requires = "from")]
    pub artifact: Option<String>,
    /// The folder holding the `regia` binaries to replace (default: the folder of the running `regia`).
    #[arg(long, value_name = "DIR")]
    pub install_dir: Option<PathBuf>,
    /// Put the version kept by the last update back.
    #[arg(long, default_value_t = false, conflicts_with = "apply_pending")]
    pub rollback: bool,
    /// Put in place the binaries an earlier update scheduled because they were in use (Windows).
    #[arg(long, default_value_t = false)]
    pub apply_pending: bool,
    /// Print JSON.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// A refusal with a stable machine code (`book/agents/engine-update.md`).
#[derive(Debug)]
pub struct Failure {
    /// Lowercase machine code.
    pub code: &'static str,
    /// One human sentence.
    pub message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<SumsError> for Failure {
    fn from(err: SumsError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl From<regia_update::ReplaceError> for Failure {
    fn from(err: regia_update::ReplaceError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

/// Runs `regia update` without a subcommand.
///
/// # Errors
/// Any refusal; with `--json` the refusal is also printed as `{"ok": false, "error": {"code", "message"}}`.
pub fn run(args: &EngineUpdateArgs) -> Result<()> {
    let result = if let Some(from) = &args.from {
        from_release(args, from)
    } else if args.rollback {
        roll_back(args)
    } else if args.apply_pending {
        apply_pending(args)
    } else {
        status(args)
    };
    match result {
        Ok((mut value, text)) => {
            if args.json {
                value["ok"] = json!(true);
                println!("{value}");
            } else {
                print!("{text}");
            }
            Ok(())
        }
        Err(failure) => {
            if args.json {
                println!(
                    "{}",
                    json!({"ok": false, "error": {"code": failure.code, "message": failure.message}})
                );
            }
            Err(anyhow!("{}: {}", failure.code, failure.message))
        }
    }
}

/// The signers to trust: every `--trust-key`, or the pinned keys when none is given.
///
/// # Errors
/// `no_pinned_key` with neither, `too_many_keys` past two, `bad_key` for a key that does not parse, `io` for a key
/// file that cannot be read.
pub fn signers(trust_keys: &[String], pinned: &[&str]) -> Result<Vec<Signer>, Failure> {
    let texts: Vec<String> = if trust_keys.is_empty() {
        pinned.iter().map(|key| (*key).to_owned()).collect()
    } else {
        let mut texts = Vec::new();
        for key in trust_keys {
            let path = Path::new(key);
            if path.is_file() {
                let bytes = sums::read_capped(path, MAX_KEY_FILE, SumsError::BadKey)?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| Failure::new("bad_key", format!("{key} is not a text key file")))?;
                texts.push(text);
            } else {
                texts.push(key.clone());
            }
        }
        texts
    };
    if texts.is_empty() {
        return Err(SumsError::NoPinnedKey.into());
    }
    if texts.len() > sums::MAX_SIGNERS {
        return Err(SumsError::TooManyKeys.into());
    }
    texts
        .iter()
        .map(|text| Signer::parse(text).map_err(Failure::from))
        .collect()
}

/// Reads and verifies `SHA256SUMS` in `dir` against `signers`.
///
/// # Errors
/// Any [`SumsError`]: missing or oversized files, a signature that is not from a trusted key or does not verify, a
/// malformed line.
pub fn verified_sums(dir: &Path, signers: &[Signer]) -> Result<SignedSums, Failure> {
    let sums_bytes = sums::read_capped(&dir.join(SUMS_FILE), sums::MAX_SUMS, SumsError::BadSums)?;
    let signature = sums::read_capped(
        &dir.join(SIGNATURE_FILE),
        sums::MAX_SIGNATURE,
        SumsError::BadSignatureFile,
    )?;
    let signature = String::from_utf8(signature)
        .map_err(|_| SumsError::BadSignatureFile(format!("{SIGNATURE_FILE} is not UTF-8")))?;
    Ok(sums::verify(&sums_bytes, &signature, signers)?)
}

/// The suffix of this platform's engine archive in a release, or `None` where the engine does not update itself
/// from an archive (macOS installs from the `.dmg`).
#[must_use]
pub fn host_archive_suffix() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("-linux-x86_64.tar.gz")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("-windows-x64.zip")
    } else {
        None
    }
}

/// Picks the archive: `wanted` when given, otherwise the one entry ending in `suffix`.
///
/// # Errors
/// `not_listed` for a named archive the sums do not list, `unsupported_host` without a suffix, `no_artifact` when
/// no entry ends in `suffix`, `ambiguous_artifact` when more than one does.
pub fn pick_artifact(
    signed: &SignedSums,
    wanted: Option<&str>,
    suffix: Option<&str>,
) -> Result<String, Failure> {
    if let Some(name) = wanted {
        if signed.sha256(name).is_none() {
            return Err(SumsError::NotListed(name.to_owned()).into());
        }
        return Ok(name.to_owned());
    }
    let suffix = suffix.ok_or_else(|| {
        Failure::new(
            "unsupported_host",
            "this platform has no engine archive to update from; name one with --artifact to check it",
        )
    })?;
    let matches: Vec<&str> = signed
        .entries()
        .iter()
        .map(|entry| entry.name.as_str())
        .filter(|name| name.ends_with(suffix))
        .collect();
    match matches.as_slice() {
        [one] => Ok((*one).to_owned()),
        [] => Err(Failure::new(
            "no_artifact",
            format!("{SUMS_FILE} lists no archive ending in {suffix}"),
        )),
        _ => Err(Failure::new(
            "ambiguous_artifact",
            format!("{SUMS_FILE} lists several archives ending in {suffix}; name one with --artifact"),
        )),
    }
}

/// The archive kind from its name.
///
/// # Errors
/// `unsupported_artifact` for anything but `.tar.gz`, `.tgz` or `.zip`.
pub fn archive_kind(name: &str) -> Result<ArchiveKind, Failure> {
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Ok(ArchiveKind::TarGz)
    } else if name.ends_with(".zip") {
        Ok(ArchiveKind::Zip)
    } else {
        Err(Failure::new(
            "unsupported_artifact",
            format!("{name} is not a .tar.gz or .zip archive"),
        ))
    }
}

fn install_dir(args: &EngineUpdateArgs) -> Result<PathBuf, Failure> {
    if let Some(dir) = &args.install_dir {
        return Ok(dir.clone());
    }
    let exe = std::env::current_exe()
        .map_err(|err| Failure::new("io", format!("cannot find the running regia: {err}")))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| Failure::new("io", "the running regia has no folder"))
}

fn from_release(args: &EngineUpdateArgs, from: &Path) -> Result<(Value, String), Failure> {
    let signers = signers(&args.trust_key, PINNED_RELEASE_KEYS)?;
    let signed = verified_sums(from, &signers)?;
    let artifact = pick_artifact(&signed, args.artifact.as_deref(), host_archive_suffix())?;
    let archive = from.join(&artifact);
    // An install hashes and unpacks its own copy in the work folder, so the file that passed the check is the
    // file that is unpacked even when the download folder changes in between.
    let local = if args.verify_only {
        None
    } else {
        let kind = archive_kind(&artifact)?;
        let root = install_dir(args)?;
        Some((kind, root.clone(), copy_in(&root, &archive)?))
    };
    let checked = local
        .as_ref()
        .map_or(archive.as_path(), |(_, _, copy)| copy.as_path());
    let size = match signed.check_file(&artifact, checked) {
        Ok(size) => size,
        Err(err) => {
            if let Some((_, root, copy)) = &local {
                let _ = std::fs::remove_file(copy);
                // Removes the work folder only when this run created it and it is empty again.
                let _ = std::fs::remove_dir(root.join(WORK_DIR));
            }
            return Err(err.into());
        }
    };
    let sha256 = signed
        .sha256(&artifact)
        .map(|hash| hex::encode(&hash))
        .unwrap_or_default();
    let mut value = json!({
        "verified": true,
        "artifact": artifact,
        "sha256": sha256,
        "size": size,
        "signer": signed.signer(),
        "trusted_comment": signed.trusted_comment(),
        "entries": signed.entries().len(),
    });
    let mut text = format!(
        "OK: {SUMS_FILE} signed by key {}\n{artifact}: {size} bytes, SHA-256 {sha256} matches\n",
        signed.signer()
    );
    let Some((kind, root, copy)) = local else {
        value["installed"] = json!(false);
        return Ok((value, text));
    };
    let outcome = install(&root, kind, &copy, &artifact);
    let _ = std::fs::remove_file(&copy);
    let outcome = outcome?;
    value["installed"] = json!(true);
    value["install_dir"] = json!(root);
    value["replaced"] = json!(outcome.replaced);
    value["scheduled"] = json!(outcome.scheduled);
    value["kept"] = json!(env!("CARGO_PKG_VERSION"));
    text.push_str(&format!(
        "replaced {} in {}; the previous version ({}) is kept for `regia update --rollback`\n",
        list(&outcome.replaced),
        root.display(),
        env!("CARGO_PKG_VERSION")
    ));
    if !outcome.scheduled.is_empty() {
        text.push_str(&format!(
            "in use, scheduled: {}; close every Regia program, then run `regia update --apply-pending`\n",
            list(&outcome.scheduled)
        ));
    }
    Ok((value, text))
}

/// Copies the downloaded archive to `<root>/.regia-update/download-<pid>.part` and returns that path.
fn copy_in(root: &Path, archive: &Path) -> Result<PathBuf, Failure> {
    let work = root.join(WORK_DIR);
    std::fs::create_dir_all(&work)
        .map_err(|err| Failure::new("io", format!("cannot create {}: {err}", work.display())))?;
    let copy = work.join(format!("download-{}.part", std::process::id()));
    if let Err(err) = std::fs::copy(archive, &copy) {
        let _ = std::fs::remove_file(&copy);
        return Err(Failure::new(
            "io",
            format!("cannot copy {} into {}: {err}", archive.display(), work.display()),
        ));
    }
    Ok(copy)
}

fn list(names: &[String]) -> String {
    if names.is_empty() {
        "nothing".to_owned()
    } else {
        names.join(", ")
    }
}

/// Unpacks a verified archive into the work folder and swaps the engine binaries it holds into `root`.
///
/// # Errors
/// `io` when the work folder cannot be prepared, `unpack_failed` for an archive the safe unpacker refuses,
/// `binary_missing` when the archive holds no `regia` binary, and any [`regia_update::ReplaceError`] code.
pub fn install(root: &Path, kind: ArchiveKind, archive: &Path, artifact: &str) -> Result<Outcome, Failure> {
    let work = root.join(WORK_DIR);
    std::fs::create_dir_all(&work)
        .map_err(|err| Failure::new("io", format!("cannot create {}: {err}", work.display())))?;
    let unpacked = work.join(format!("unpacked-{}", std::process::id()));
    if unpacked.exists() {
        std::fs::remove_dir_all(&unpacked)
            .map_err(|err| Failure::new("io", format!("cannot clear {}: {err}", unpacked.display())))?;
    }
    let result = unpack(kind, archive, &unpacked)
        .map_err(|err| Failure::new("unpack_failed", format!("{artifact}: {err}")))
        .and_then(|()| binaries(&unpacked))
        .and_then(|files| {
            Replacer::new(root, WORK_DIR)
                .replace(&files, env!("CARGO_PKG_VERSION"), artifact)
                .map_err(Failure::from)
        });
    // The unpacked copy is scratch either way; the replacer keeps its own staged and previous copies.
    let _ = std::fs::remove_dir_all(&unpacked);
    result
}

/// The engine binaries in an unpacked release: at its top or in its one top folder.
fn binaries(unpacked: &Path) -> Result<Vec<ReplaceFile>, Failure> {
    let read = |dir: &Path| -> Result<Vec<PathBuf>, Failure> {
        let entries = std::fs::read_dir(dir)
            .map_err(|err| Failure::new("io", format!("cannot read {}: {err}", dir.display())))?;
        Ok(entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect())
    };
    let top = read(unpacked)?;
    let dir = match top.as_slice() {
        [only] if only.is_dir() => only.clone(),
        _ => unpacked.to_path_buf(),
    };
    let mut files = Vec::new();
    for base in BINARIES {
        let name = format!("{base}{}", std::env::consts::EXE_SUFFIX);
        let source = dir.join(&name);
        if !source.is_file() {
            continue;
        }
        let file = File::open(&source)
            .map_err(|err| Failure::new("io", format!("cannot read {}: {err}", source.display())))?;
        let (sha256, _) = digest::sha256_reader(file)
            .map_err(|err| Failure::new("io", format!("cannot read {}: {err}", source.display())))?;
        files.push(ReplaceFile {
            name,
            source,
            sha256,
            exec: true,
        });
    }
    let regia = format!("regia{}", std::env::consts::EXE_SUFFIX);
    if !files.iter().any(|file| file.name == regia) {
        return Err(Failure::new(
            "binary_missing",
            format!("the archive holds no {regia} binary"),
        ));
    }
    Ok(files)
}

fn previous_json(previous: &Previous) -> Value {
    json!({
        "from": previous.from,
        "to": previous.to,
        "files": previous.entries.iter().map(|entry| json!({
            "name": entry.name,
            "had_old": entry.had_old,
            "scheduled": entry.scheduled,
        })).collect::<Vec<_>>(),
    })
}

fn roll_back(args: &EngineUpdateArgs) -> Result<(Value, String), Failure> {
    let root = install_dir(args)?;
    let previous = Replacer::new(&root, WORK_DIR).roll_back()?;
    let text = format!(
        "rolled back {} to {} (from {})\n",
        root.display(),
        previous.from,
        previous.to
    );
    Ok((
        json!({ "install_dir": root, "rolled_back": previous_json(&previous) }),
        text,
    ))
}

fn apply_pending(args: &EngineUpdateArgs) -> Result<(Value, String), Failure> {
    let root = install_dir(args)?;
    let outcome = match Replacer::new(&root, WORK_DIR).apply_pending() {
        None => Outcome::default(),
        Some(result) => result?,
    };
    let mut text = format!("put in place: {}\n", list(&outcome.replaced));
    if !outcome.scheduled.is_empty() {
        text.push_str(&format!("still in use: {}\n", list(&outcome.scheduled)));
    }
    Ok((
        json!({ "install_dir": root, "replaced": outcome.replaced, "scheduled": outcome.scheduled }),
        text,
    ))
}

fn status(args: &EngineUpdateArgs) -> Result<(Value, String), Failure> {
    let root = install_dir(args)?;
    let replacer = Replacer::new(&root, WORK_DIR);
    let previous = replacer.previous();
    let pending = replacer.pending();
    let mut text = format!("regia {} in {}\n", env!("CARGO_PKG_VERSION"), root.display());
    match &previous {
        Some(previous) => text.push_str(&format!(
            "kept for --rollback: {} (updated to {})\n",
            previous.from, previous.to
        )),
        None => text.push_str("no previous version kept\n"),
    }
    if !pending.is_empty() {
        text.push_str(&format!(
            "scheduled: {}; run `regia update --apply-pending`\n",
            pending.join(", ")
        ));
    }
    text.push_str(&format!(
        "pinned release keys: {}\n",
        if PINNED_RELEASE_KEYS.is_empty() {
            "none (pass --trust-key)"
        } else {
            "set"
        }
    ));
    Ok((
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "install_dir": root,
            "previous": previous.as_ref().map(previous_json),
            "pending": pending,
            "pinned_keys": PINNED_RELEASE_KEYS.len(),
        }),
        text,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_kinds_follow_the_name() {
        assert!(matches!(
            archive_kind("regia-v1-linux-x86_64.tar.gz"),
            Ok(ArchiveKind::TarGz)
        ));
        assert!(matches!(archive_kind("a.tgz"), Ok(ArchiveKind::TarGz)));
        assert!(matches!(
            archive_kind("regia-v1-windows-x64.zip"),
            Ok(ArchiveKind::Zip)
        ));
        assert_eq!(
            archive_kind("regia-v1-macos-arm64.dmg")
                .err()
                .map(|failure| failure.code),
            Some("unsupported_artifact")
        );
    }

    #[test]
    fn no_key_pinned_and_none_given_is_refused() {
        assert_eq!(
            signers(&[], &[]).err().map(|failure| failure.code),
            Some("no_pinned_key")
        );
        let three = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        assert_eq!(
            signers(&three, &[]).err().map(|failure| failure.code),
            Some("too_many_keys")
        );
        let bad = vec!["not a key".to_owned()];
        assert_eq!(
            signers(&bad, &[]).err().map(|failure| failure.code),
            Some("bad_key")
        );
    }

    #[test]
    fn this_build_pins_at_most_two_keys_that_parse() {
        assert!(PINNED_RELEASE_KEYS.len() <= sums::MAX_SIGNERS);
        for key in PINNED_RELEASE_KEYS {
            assert!(Signer::parse(key).is_ok(), "pinned key {key} does not parse");
        }
    }
}
