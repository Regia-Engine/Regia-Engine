// SPDX-License-Identifier: MPL-2.0
//! `regia update keygen`, `regia update manifest` and `regia update verify`: the release owner's tools for the
//! signed update manifests a game's self-updater reads (`regia_update`, ADR-14442, ADR-14850; book
//! `how-to/ship-self-updates.md`).
//!
//! The private key is a 32-byte Ed25519 seed written as 64 hex digits. It is read from `--key-file FILE` or from
//! the environment variable named by `--key-env NAME`, and is never printed. The game trusts the public key as
//! `ed25519:<64 hex digits>`.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand};
use regia_update::manifest::{MAX_ENVELOPE, parse_version, url_acceptable};
use regia_update::sign::{PlatformFile, SigningKey, manifest_text, sign_manifest};
use regia_update::{DEFAULT_CONTEXT, Trust, digest, hex, verify};
use serde_json::json;

/// `regia update` subcommands.
#[derive(Debug, Subcommand)]
pub enum UpdateCommand {
    /// Make a new signing key: writes the private seed to `--out` (the file must not exist) and prints the
    /// public key as `ed25519:<hex>`.
    Keygen(KeygenArgs),
    /// Write and sign an update manifest for one release.
    Manifest(ManifestArgs),
    /// Check a signed manifest against one or two public keys and print what it offers.
    Verify(VerifyArgs),
}

/// `regia update keygen` arguments.
#[derive(Debug, Args)]
pub struct KeygenArgs {
    /// Where to write the private key (kept out of the repository; the file must not exist).
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
    /// Print JSON.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// `regia update manifest` arguments.
#[derive(Debug, Args)]
pub struct ManifestArgs {
    /// The release version (semver, an optional leading `v`).
    #[arg(long)]
    pub version: String,
    /// The release's network protocol number (informational).
    #[arg(long)]
    pub protocol: u32,
    /// The oldest launcher that may install this release by itself.
    #[arg(long, default_value = "0.0.0", value_name = "VERSION")]
    pub min_launcher: String,
    /// Kill switch: players and servers download and install nothing while it is set.
    #[arg(long, default_value_t = false)]
    pub halt: bool,
    /// A one-line message shown with a halt.
    #[arg(long, default_value = "")]
    pub message: String,
    /// Also accept `http://127.0.0.1:PORT/` archive URLs, for a local test channel.
    #[arg(long, default_value_t = false)]
    pub local_test: bool,
    /// One platform archive: `--asset PLATFORM URL ARCHIVE` (platform keys such as `linux-x86_64`,
    /// `windows-x86_64`). Repeat for each platform.
    #[arg(long, num_args = 3, value_names = ["PLATFORM", "URL", "ARCHIVE"], action = clap::ArgAction::Append)]
    pub asset: Vec<String>,
    /// The private key file written by `regia update keygen`.
    #[arg(long, value_name = "FILE", conflicts_with = "key_env")]
    pub key_file: Option<PathBuf>,
    /// The environment variable holding the private key's 64 hex digits.
    #[arg(long, value_name = "NAME")]
    pub key_env: Option<String>,
    /// The signing context the game trusts (the default is the engine's).
    #[arg(long, value_name = "TEXT")]
    pub context: Option<String>,
    /// Where to write the signed manifest.
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
    /// Print JSON.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// `regia update verify` arguments.
#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// The signed manifest file.
    pub file: PathBuf,
    /// A trusted public key, `ed25519:<64 hex digits>`; give it twice during a key rotation.
    #[arg(long = "public-key", value_name = "KEY", required = true)]
    pub public_key: Vec<String>,
    /// The signing context the game trusts (the default is the engine's).
    #[arg(long, value_name = "TEXT")]
    pub context: Option<String>,
    /// Print JSON.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// `regia update`: a manifest subcommand, or with none the engine's own update flags.
#[derive(Debug, Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_long_help = ENGINE_UPDATE_HELP
)]
pub struct UpdateArgs {
    /// The manifest subcommand; without one, `regia update` updates or reports on the engine itself.
    #[command(subcommand)]
    pub command: Option<UpdateCommand>,
    /// The engine's own update flags.
    #[command(flatten)]
    pub engine: super::engine_update::EngineUpdateArgs,
}

/// The examples and exit codes `regia update --help` prints.
const ENGINE_UPDATE_HELP: &str = "\
Updating the engine itself (no subcommand):
  regia update --from ~/Downloads/regia-v0.9.2 --verify-only
      check SHA256SUMS.minisig against the pinned release key, then the archive's SHA-256; change nothing
  regia update --from ~/Downloads/regia-v0.9.2 --trust-key release.pub
      the same, then swap regia and regia-editor and keep the old ones
  regia update --rollback       put the kept version back
  regia update --apply-pending  put in place binaries that were in use (Windows)
  regia update                  show the kept version and anything scheduled

Exit codes: 0 done, 1 refused (with --json the reason is {\"ok\": false, \"error\": {\"code\", \"message\"}}),
2 bad arguments. See book/agents/engine-update.md and book/user-guide/release-signing.md.";

/// Runs `regia update`.
///
/// # Errors
/// Bad arguments, an unreadable or invalid key, an archive that cannot be read, a URL that is not `https`
/// (or loopback with `--local-test`), a manifest that does not verify, or an output that cannot be written; for the
/// engine's own update, any refusal of [`super::engine_update::run`].
pub fn run(args: &UpdateArgs) -> Result<()> {
    match &args.command {
        Some(UpdateCommand::Keygen(args)) => keygen(args),
        Some(UpdateCommand::Manifest(args)) => manifest(args),
        Some(UpdateCommand::Verify(args)) => verify_file(args),
        None => super::engine_update::run(&args.engine),
    }
}

fn context_bytes(context: Option<&String>) -> Vec<u8> {
    context.map_or_else(|| DEFAULT_CONTEXT.to_vec(), |text| text.as_bytes().to_vec())
}

fn keygen(args: &KeygenArgs) -> Result<()> {
    if args.out.exists() {
        bail!(
            "{} already exists; a key file is never overwritten",
            args.out.display()
        );
    }
    let (key, seed) = SigningKey::generate().map_err(|err| anyhow!(err))?;
    write_private(&args.out, &format!("{seed}\n"))?;
    let public = key.public_key_text();
    if args.json {
        println!(
            "{}",
            json!({ "ok": true, "private_key_file": args.out, "public_key": public })
        );
    } else {
        println!(
            "private key written to {} (keep it secret and backed up; never commit it)",
            args.out.display()
        );
        println!("public key (the game's trusted update key):");
        println!("{public}");
    }
    Ok(())
}

/// Creates `path` (never an existing file) readable only by its owner where the OS supports it.
fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut file = regia_net::private_file::create_private(path)
        .with_context(|| format!("creating the key file {}", path.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("writing the key file {}", path.display()))
}

/// An archive URL the manifest command signs: `https`, or with `local_test` also `http://127.0.0.1:PORT/`.
#[must_use]
pub fn asset_url_allowed(url: &str, local_test: bool) -> bool {
    url_acceptable(url) && (url.starts_with("https://") || local_test)
}

fn signing_key(args: &ManifestArgs) -> Result<SigningKey> {
    match (&args.key_file, &args.key_env) {
        (Some(path), _) => SigningKey::from_file(path).map_err(|err| anyhow!("{}: {err}", path.display())),
        (None, Some(name)) => {
            let text =
                std::env::var(name).map_err(|_| anyhow!("the environment variable {name} is not set"))?;
            SigningKey::from_hex(&text).map_err(|err| anyhow!("{name}: {err}"))
        }
        (None, None) => bail!("give the private key with --key-file FILE or --key-env NAME"),
    }
}

fn manifest(args: &ManifestArgs) -> Result<()> {
    let version = parse_version(&args.version)
        .ok_or_else(|| anyhow!("--version {:?} is not a semver version", args.version))?
        .to_string();
    let min_launcher = parse_version(&args.min_launcher)
        .ok_or_else(|| anyhow!("--min-launcher {:?} is not a semver version", args.min_launcher))?
        .to_string();
    if args.asset.is_empty() && !args.halt {
        bail!("give at least one --asset PLATFORM URL ARCHIVE (or --halt)");
    }
    let key = signing_key(args)?;
    let context = context_bytes(args.context.as_ref());
    let mut hashed = Vec::new();
    for triple in args.asset.chunks(3) {
        let [platform, url, archive] = triple else {
            bail!("--asset needs PLATFORM URL ARCHIVE");
        };
        if !asset_url_allowed(url, args.local_test) {
            if args.local_test {
                bail!("the URL for {platform} is neither https nor http://127.0.0.1:PORT/");
            }
            bail!("the URL for {platform} is not https");
        }
        let file = File::open(archive).with_context(|| format!("opening {archive}"))?;
        let (sha256, size) = digest::sha256_reader(file).with_context(|| format!("reading {archive}"))?;
        hashed.push((platform.as_str(), url.as_str(), size, sha256));
    }
    let files: Vec<PlatformFile<'_>> = hashed
        .iter()
        .map(|&(platform, url, size, sha256)| PlatformFile {
            platform,
            url,
            size,
            sha256,
        })
        .collect();
    let text = manifest_text(
        &version,
        args.protocol,
        &min_launcher,
        args.halt,
        &args.message,
        &files,
    );
    let envelope = sign_manifest(&key, &context, &text);
    // The written file must pass the same check the game runs, with the key that signed it.
    let trust = Trust::from_key_texts(&[&key.public_key_text()], context.clone())
        .map_err(|err| anyhow!("{err:?}"))?;
    verify(envelope.as_bytes(), &trust)
        .map_err(|err| anyhow!("the manifest failed its own check: {err:?}"))?;
    std::fs::write(&args.out, &envelope).with_context(|| format!("writing {}", args.out.display()))?;
    if args.json {
        println!(
            "{}",
            json!({
                "ok": true,
                "out": args.out,
                "version": version,
                "protocol": args.protocol,
                "platforms": files.len(),
                "halt": args.halt,
                "public_key": key.public_key_text(),
            })
        );
    } else {
        println!(
            "wrote {} (version {version}, protocol {}, {} platform(s){})",
            args.out.display(),
            args.protocol,
            files.len(),
            if args.halt { ", HALT" } else { "" }
        );
        println!("signed with {}", key.public_key_text());
    }
    Ok(())
}

fn verify_file(args: &VerifyArgs) -> Result<()> {
    let bytes = read_bounded(&args.file)?;
    let keys: Vec<&str> = args.public_key.iter().map(String::as_str).collect();
    let trust = Trust::from_key_texts(&keys, context_bytes(args.context.as_ref()))
        .map_err(|err| anyhow!("--public-key: {err:?}"))?;
    let manifest = verify(&bytes, &trust).map_err(|err| anyhow!("{}: {err:?}", args.file.display()))?;
    if args.json {
        let platforms: serde_json::Map<String, serde_json::Value> = manifest
            .platforms
            .iter()
            .map(|(platform, artifact)| {
                (
                    platform.clone(),
                    json!({ "url": artifact.url, "size": artifact.size, "sha256": hex::encode(&artifact.sha256) }),
                )
            })
            .collect();
        println!(
            "{}",
            json!({
                "ok": true,
                "version": manifest.version.to_string(),
                "protocol": manifest.protocol,
                "min_launcher": manifest.min_launcher.to_string(),
                "halt": manifest.halt,
                "message": manifest.message,
                "platforms": platforms,
            })
        );
    } else {
        println!(
            "OK: version {} protocol {} min_launcher {} halt {}",
            manifest.version, manifest.protocol, manifest.min_launcher, manifest.halt
        );
        for (platform, artifact) in &manifest.platforms {
            println!(
                "  {platform}: {} bytes sha256 {} {}",
                artifact.size,
                hex::encode(&artifact.sha256),
                artifact.url
            );
        }
    }
    Ok(())
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_ENVELOPE as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() > MAX_ENVELOPE {
        bail!(
            "{} is larger than a manifest can be ({MAX_ENVELOPE} bytes)",
            path.display()
        );
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::asset_url_allowed;

    /// The update signing key is readable by this account only, whatever the folder passes on.
    #[cfg(windows)]
    #[test]
    fn the_key_file_does_not_inherit_the_folders_access() -> anyhow::Result<()> {
        let dir = regia_test_utils::TempDir::new("update-key-dacl");
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, b"x")?;
        let before = crate::owner_only::acl_entries(&plain)?;
        let key = dir.path().join("update.key");
        super::write_private(&key, "secret\n")?;
        crate::owner_only::assert_owner_only(&key, &before)
    }

    #[test]
    fn only_a_local_test_manifest_may_name_a_loopback_http_archive() {
        assert!(asset_url_allowed("https://example.org/a.tar.gz", false));
        assert!(!asset_url_allowed("http://127.0.0.1:8000/a.tar.gz", false));
        assert!(asset_url_allowed("http://127.0.0.1:8000/a.tar.gz", true));
        assert!(!asset_url_allowed("http://example.org/a.tar.gz", true));
        assert!(!asset_url_allowed("http://127.0.0.10/a.tar.gz", true));
        assert!(!asset_url_allowed("http://localhost:8000/a.tar.gz", true));
    }
}
