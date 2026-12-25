// SPDX-License-Identifier: MIT-0
//! Headless handoff sample.
//!
//! `serve` writes a synthetic bundle, listens, and prints `uri=` on stdout and an ASCII QR on stderr.
//! `recv` pulls that URI into a directory.
//! `soak-serve` and `soak-recv` are the large-file pair. `soak-recv` pauses and resumes in process
//! so the partial file and the chunk bitmap survive.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use regia_handoff::{
    BUNDLE_SCHEMA, BundleManifest, BundleOffer, BundleReceiver, BundleServer, DEFAULT_CHUNK_SIZE,
    DEFAULT_IDLE, HandoffError, PairingPayload, PlatformPackages, PortChoice, ReceiveEvent, ReceiveRequest,
    ServeEvent, file_sha256, import_regiabundle, write_regiabundle,
};

fn main() {
    if let Err(err) = run() {
        eprintln!("handoff_demo: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), HandoffError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("");
    match cmd {
        "serve" => serve(&args, false),
        "soak-serve" => serve(&args, true),
        "recv" => recv(&args),
        "soak-recv" => soak_recv(&args),
        "pack-regiabundle" => pack_regiabundle(&args),
        "import-regiabundle" => import_bundle_cmd(&args),
        _ => Err(HandoffError::Protocol(
            "usage: handoff_demo serve|soak-serve|recv|soak-recv|pack-regiabundle|import-regiabundle  see --bytes --file --out --game-id --name --port --idle-secs --uri --dest --kills --kill-after".to_owned(),
        )),
    }
}

fn serve(args: &[String], soak: bool) -> Result<(), HandoffError> {
    let bytes = flag_u64(args, "--bytes")?.unwrap_or(if soak { 64 * 1024 * 1024 } else { 64 * 1024 });
    let idle_secs =
        flag_u64(args, "--idle-secs")?.unwrap_or(if soak { 7200 } else { DEFAULT_IDLE.as_secs() });
    let port = flag_u64(args, "--port")?.unwrap_or(0);
    let file = flag(args, "--file")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("handoff-bundle.bin"));
    write_synth(&file, bytes)?;
    let sha = file_sha256(&file)?;
    let manifest = manifest_for("bundle.bin", bytes, DEFAULT_CHUNK_SIZE, &sha)?;
    let port = if port == 0 {
        PortChoice::Ephemeral
    } else {
        let fixed = u16::try_from(port).map_err(|_| HandoffError::BadPayload("port".to_owned()))?;
        PortChoice::Fixed(fixed)
    };
    let handle = BundleServer::start(BundleOffer {
        path: file,
        manifest,
        game_id: "sample.game".to_owned(),
        package_id: "org.example.sample".to_owned(),
        port,
        idle_timeout: Duration::from_secs(idle_secs),
    })?;
    let uri = handle.payload().to_uri()?;
    let key_hex: String = handle.payload().key.iter().map(|b| format!("{b:02x}")).collect();
    println!("uri={uri}");
    eprintln!("port={}", handle.port());
    eprintln!("short_code={}", handle.payload().short_code());
    eprintln!("key_hex={key_hex}");
    eprintln!("{}", handle.qr_modules()?.to_ascii());
    loop {
        for event in handle.poll() {
            match event {
                ServeEvent::Progress { sent, total } => eprintln!("progress {sent} {total}"),
                ServeEvent::Completed => {
                    eprintln!("completed");
                    return Ok(());
                }
                ServeEvent::Cancelled => return Err(HandoffError::Cancelled),
                ServeEvent::TimedOut => return Err(HandoffError::Expired),
                ServeEvent::Error { message } => return Err(HandoffError::Protocol(message)),
                ServeEvent::PeerConnected { address } => eprintln!("peer {address}"),
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn pack_regiabundle(args: &[String]) -> Result<(), HandoffError> {
    let out = PathBuf::from(flag(args, "--out").ok_or_else(|| HandoffError::BadPayload("out".to_owned()))?);
    let game_id = flag(args, "--game-id").unwrap_or("sample.game");
    let name = flag(args, "--name").unwrap_or("bundle.bin");
    let file = match flag(args, "--file") {
        Some(path) => PathBuf::from(path),
        None => {
            let bytes = flag_u64(args, "--bytes")?.unwrap_or(64 * 1024);
            let tmp = out.with_extension("payload.bin");
            write_synth(&tmp, bytes)?;
            tmp
        }
    };
    let size = std::fs::metadata(&file)?.len();
    let sha = file_sha256(&file)?;
    let mut manifest = manifest_for(name, size, DEFAULT_CHUNK_SIZE, &sha)?;
    manifest.game_id = game_id.to_owned();
    write_regiabundle(&manifest, &file, &out)?;
    println!("packed={} sha256={sha} size={size}", out.display());
    Ok(())
}

fn import_bundle_cmd(args: &[String]) -> Result<(), HandoffError> {
    let file =
        PathBuf::from(flag(args, "--file").ok_or_else(|| HandoffError::BadPayload("file".to_owned()))?);
    let dest =
        PathBuf::from(flag(args, "--dest").ok_or_else(|| HandoffError::BadPayload("dest".to_owned()))?);
    let game_id = flag(args, "--game-id").unwrap_or("sample.game");
    let (final_path, manifest) = import_regiabundle(&file, game_id, &dest)?;
    println!(
        "verified={} game_id={} sha256={} size={}",
        final_path.display(),
        manifest.game_id,
        manifest.sha256,
        manifest.size
    );
    Ok(())
}

fn recv(args: &[String]) -> Result<(), HandoffError> {
    let uri = flag(args, "--uri").ok_or_else(|| HandoffError::BadPayload("uri".to_owned()))?;
    let dest =
        PathBuf::from(flag(args, "--dest").ok_or_else(|| HandoffError::BadPayload("dest".to_owned()))?);
    let payload = PairingPayload::parse(uri)?;
    let handle = BundleReceiver::start(payload, &dest)?;
    wait_receive(&handle, None).map(|_| ())
}

fn soak_recv(args: &[String]) -> Result<(), HandoffError> {
    let uri = flag(args, "--uri").ok_or_else(|| HandoffError::BadPayload("uri".to_owned()))?;
    let dest =
        PathBuf::from(flag(args, "--dest").ok_or_else(|| HandoffError::BadPayload("dest".to_owned()))?);
    let kills = u32::try_from(flag_u64(args, "--kills")?.unwrap_or(2))
        .map_err(|_| HandoffError::BadPayload("kills".to_owned()))?;
    let kill_after = u32::try_from(flag_u64(args, "--kill-after")?.unwrap_or(1000))
        .map_err(|_| HandoffError::BadPayload("kill-after".to_owned()))?;
    let payload = PairingPayload::parse(uri)?;
    let mut pauses_left = kills;
    loop {
        let stop = if pauses_left == 0 { None } else { Some(kill_after) };
        let handle = BundleReceiver::start_request(
            payload.clone(),
            ReceiveRequest {
                dest_dir: dest.clone(),
                stop_after_new_chunks: stop,
            },
        )?;
        match wait_receive(&handle, stop)? {
            Wait::Paused => {
                pauses_left = pauses_left.saturating_sub(1);
                eprintln!("paused remaining={pauses_left}");
                drop(handle);
            }
            Wait::Verified => return Ok(()),
        }
    }
}

enum Wait {
    Paused,
    Verified,
}

fn wait_receive(
    handle: &regia_handoff::ReceiveHandle,
    expect_pause: Option<u32>,
) -> Result<Wait, HandoffError> {
    loop {
        for event in handle.poll() {
            match event {
                ReceiveEvent::Progress { received, total } => eprintln!("progress {received} {total}"),
                ReceiveEvent::Connecting { address } => eprintln!("connecting {address}"),
                ReceiveEvent::Verified { path, .. } => {
                    eprintln!("verified {}", path.display());
                    return Ok(Wait::Verified);
                }
                ReceiveEvent::Failed { reason } if reason == "paused" && expect_pause.is_some() => {
                    return Ok(Wait::Paused);
                }
                ReceiveEvent::Failed { reason } => return Err(reason_err(&reason)),
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn reason_err(reason: &str) -> HandoffError {
    match reason {
        "expired" => HandoffError::Expired,
        "refused" => HandoffError::Refused,
        "tampered" => HandoffError::Tampered,
        "hash_mismatch" => HandoffError::HashMismatch,
        "cancelled" => HandoffError::Cancelled,
        "no_address" => HandoffError::NoAddress,
        "io" => HandoffError::Io(std::io::Error::other("receive")),
        other => HandoffError::Protocol(other.to_owned()),
    }
}

fn manifest_for(name: &str, size: u64, chunk_size: u32, sha: &str) -> Result<BundleManifest, HandoffError> {
    let manifest = BundleManifest {
        schema: BUNDLE_SCHEMA.to_owned(),
        game_id: "sample.game".to_owned(),
        game_display_name: "Sample".to_owned(),
        packages: PlatformPackages {
            android: "org.example.sample".to_owned(),
            ios: String::new(),
            windows: String::new(),
            linux: String::new(),
            macos: String::new(),
        },
        name: name.to_owned(),
        size,
        sha256: sha.to_owned(),
        chunk_size,
        kind: "save".to_owned(),
        kind_version: 1,
        rules_id: "rules.sample".to_owned(),
        min_game_version: "1".to_owned(),
    };
    manifest.validate()?;
    Ok(manifest)
}

fn write_synth(path: &Path, size: u64) -> Result<(), HandoffError> {
    let mut file = File::create(path)?;
    let mut buf = [0u8; 64 * 1024];
    let mut offset = 0u64;
    let cap = u64::try_from(buf.len()).map_err(|_| HandoffError::Protocol("buffer".to_owned()))?;
    while offset < size {
        let n = usize::try_from((size - offset).min(cap))
            .map_err(|_| HandoffError::Protocol("buffer".to_owned()))?;
        for (i, slot) in buf[..n].iter_mut().enumerate() {
            let at = offset + u64::try_from(i).unwrap_or(0);
            *slot = synth_byte(at);
        }
        file.write_all(&buf[..n])?;
        offset += u64::try_from(n).unwrap_or(0);
    }
    file.sync_all()?;
    Ok(())
}

fn synth_byte(offset: u64) -> u8 {
    u8::try_from(offset.wrapping_mul(131).wrapping_add(17) & 0xff).unwrap_or(0)
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
}

fn flag_u64(args: &[String], name: &str) -> Result<Option<u64>, HandoffError> {
    match flag(args, name) {
        None => Ok(None),
        Some(text) => text
            .parse()
            .map(Some)
            .map_err(|_| HandoffError::BadPayload(name.to_owned())),
    }
}
