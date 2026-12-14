// SPDX-License-Identifier: MPL-2.0
//! The headless-browser harness shared by the browser rows of `tests/web_net.rs` (WSS) and
//! `tests/web_net_browser_wt.rs` (WebTransport): the page host that serves the probe page and the
//! wasm-bindgen package of `examples/web_net_browser.rs` and records the page's `/result?<text>`,
//! the gateway's test certificate, and the browser command line.
//!
//! Two browsers, picked from the environment ([`Browser::from_env`]):
//! - Chrome (or Chrome for Testing): a self-signed certificate, trusted by its key alone through
//!   `--ignore-certificate-errors-spki-list`.
//! - Firefox: Firefox has no key-pin flag, so the gateway presents a leaf signed by a throwaway
//!   test CA, and the throwaway profile's NSS database (made with `certutil`) trusts that CA for
//!   TLS servers. Nothing else is trusted differently; validation stays on in both.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Base64 SHA-256 of a DER `SubjectPublicKeyInfo`: the value of Chrome's
/// `--ignore-certificate-errors-spki-list`, which trusts exactly that key (validation stays on).
fn spki_pin(subject_public_key_info: &[u8]) -> String {
    base64(ring::digest::digest(&ring::digest::SHA256, subject_public_key_info).as_ref())
}

/// Lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unpercent(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(v) = text
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Serves `page` at `/` and the probe package files from `pkg` on `listener` until `stop`; records
/// the text of `/result?<text>` in `result`.
pub fn page_host(
    listener: TcpListener,
    page: String,
    pkg: PathBuf,
    result: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::Relaxed) {
        let Ok((stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let Ok(mut write) = stream.try_clone() else {
            continue;
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            continue;
        }
        loop {
            let mut header = String::new();
            match reader.read_line(&mut header) {
                Ok(n) if n > 2 => {}
                _ => break,
            }
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/");
        let (status, kind, body): (&str, &str, Vec<u8>) = if path == "/" {
            ("200 OK", "text/html; charset=utf-8", page.clone().into_bytes())
        } else if let Some(text) = path.strip_prefix("/result?") {
            *result.lock().unwrap_or_else(PoisonError::into_inner) = Some(unpercent(text));
            ("204 No Content", "text/plain", Vec::new())
        } else if let Some(name) = path
            .strip_prefix('/')
            .filter(|n| *n == "web_net_browser.js" || *n == "web_net_browser_bg.wasm")
        {
            let kind = if name.ends_with(".wasm") {
                "application/wasm"
            } else {
                "text/javascript"
            };
            match std::fs::read(pkg.join(name)) {
                Ok(bytes) => ("200 OK", kind, bytes),
                Err(_) => ("404 Not Found", "text/plain", Vec::new()),
            }
        } else {
            ("404 Not Found", "text/plain", Vec::new())
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = write.write_all(head.as_bytes());
        let _ = write.write_all(&body);
        let _ = write.flush();
    }
}

/// The headless browser a browser row runs.
#[derive(Debug, Clone)]
pub enum Browser {
    /// `REGIA_WEB_NET_CHROME`, with `REGIA_WEB_NET_CHROME_LIBS` as its `LD_LIBRARY_PATH`.
    Chrome {
        /// The Chrome or Chrome for Testing binary.
        path: PathBuf,
        /// `LD_LIBRARY_PATH`, when given.
        libs: Option<String>,
    },
    /// `REGIA_WEB_NET_FIREFOX`, with `REGIA_WEB_NET_FIREFOX_LIBS` as its `LD_LIBRARY_PATH` and
    /// NSS `certutil` from `REGIA_WEB_NET_CERTUTIL` (default: `certutil` on `PATH`).
    Firefox {
        /// The Firefox binary.
        path: PathBuf,
        /// `LD_LIBRARY_PATH`, when given.
        libs: Option<String>,
        /// NSS `certutil`.
        certutil: PathBuf,
    },
}

impl Browser {
    /// Chrome when `REGIA_WEB_NET_CHROME` is set, else Firefox when `REGIA_WEB_NET_FIREFOX` is.
    pub fn from_env() -> Option<Self> {
        if let Some(path) = std::env::var_os("REGIA_WEB_NET_CHROME") {
            return Some(Self::Chrome {
                path: path.into(),
                libs: std::env::var("REGIA_WEB_NET_CHROME_LIBS").ok(),
            });
        }
        let path = std::env::var_os("REGIA_WEB_NET_FIREFOX")?;
        Some(Self::Firefox {
            path: path.into(),
            libs: std::env::var("REGIA_WEB_NET_FIREFOX_LIBS").ok(),
            certutil: std::env::var_os("REGIA_WEB_NET_CERTUTIL")
                .map_or_else(|| PathBuf::from("certutil"), PathBuf::from),
        })
    }

    /// `chrome` or `firefox`, for messages.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Chrome { .. } => "chrome",
            Self::Firefox { .. } => "firefox",
        }
    }

    /// The gateway certificate this browser can be made to trust (see the module docs).
    pub fn test_certificate(&self) -> TestCertificate {
        let names = vec!["127.0.0.1".to_string(), "localhost".to_string()];
        match self {
            Self::Chrome { .. } => {
                use rcgen::PublicKeyData;
                let c = rcgen::generate_simple_self_signed(names).expect("self-signed cert");
                TestCertificate {
                    chain_der: vec![c.cert.der().to_vec()],
                    key_pkcs8_der: c.signing_key.serialize_der(),
                    spki_pin: spki_pin(&c.signing_key.subject_public_key_info()),
                    ca_der: None,
                }
            }
            Self::Firefox { .. } => {
                use rcgen::{
                    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose,
                    IsCa, KeyPair, KeyUsagePurpose,
                };
                let mut ca = CertificateParams::new(Vec::<String>::new()).expect("ca params");
                ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
                ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
                ca.distinguished_name
                    .push(DnType::CommonName, "regia web_net test CA");
                let ca =
                    CertifiedIssuer::self_signed(ca, KeyPair::generate().expect("ca key")).expect("ca cert");
                let mut leaf = CertificateParams::new(names).expect("leaf params");
                leaf.distinguished_name.push(DnType::CommonName, "127.0.0.1");
                leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
                leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
                leaf.use_authority_key_identifier_extension = true;
                let key = KeyPair::generate().expect("leaf key");
                let cert = leaf.signed_by(&key, &ca).expect("leaf cert");
                TestCertificate {
                    chain_der: vec![cert.der().to_vec(), ca.der().to_vec()],
                    key_pkcs8_der: key.serialize_der(),
                    spki_pin: String::new(),
                    ca_der: Some(ca.der().to_vec()),
                }
            }
        }
    }

    /// The command that opens `url` headless in a throwaway profile under `profile`, trusting
    /// `cert` as described in the module docs. `chrome_flags` are passed to Chrome only. Firefox's
    /// profile (NSS database with the test CA, quiet prefs) is made here.
    pub fn command(
        &self,
        cert: &TestCertificate,
        profile: &Path,
        chrome_flags: &[String],
        url: &str,
    ) -> std::io::Result<Command> {
        match self {
            Self::Chrome { path, libs } => Ok(chrome_command(
                path,
                libs.as_deref(),
                &cert.spki_pin,
                profile,
                chrome_flags,
                url,
            )),
            Self::Firefox { path, libs, certutil } => {
                let dir = profile.join("firefox");
                std::fs::create_dir_all(&dir)?;
                let ca = cert
                    .ca_der
                    .as_ref()
                    .ok_or_else(|| std::io::Error::other("firefox needs a CA-signed test certificate"))?;
                let ca_path = profile.join("test-ca.der");
                std::fs::write(&ca_path, ca)?;
                let db = format!("sql:{}", dir.display());
                certutil_run(certutil, &["-N", "-d", &db, "--empty-password"])?;
                let ca_arg = ca_path.display().to_string();
                certutil_run(
                    certutil,
                    &[
                        "-A",
                        "-d",
                        &db,
                        "-n",
                        "regia-web-net-test-ca",
                        "-t",
                        "C,,",
                        "-i",
                        &ca_arg,
                    ],
                )?;
                std::fs::write(dir.join("user.js"), FIREFOX_PREFS)?;
                let mut command = Command::new(path);
                command
                    .args(["--headless", "--no-remote", "--profile"])
                    .arg(&dir)
                    .arg(url)
                    .env("MOZ_HEADLESS", "1")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Some(libs) = libs {
                    command.env("LD_LIBRARY_PATH", libs);
                }
                Ok(command)
            }
        }
    }
}

/// The gateway's test certificate for one run (see [`Browser::test_certificate`]).
#[derive(Debug, Clone)]
pub struct TestCertificate {
    /// The chain the gateway presents, leaf first, DER.
    pub chain_der: Vec<Vec<u8>>,
    /// The leaf's PKCS#8 private key, DER.
    pub key_pkcs8_der: Vec<u8>,
    spki_pin: String,
    ca_der: Option<Vec<u8>>,
}

/// Quiet prefs for a throwaway headless Firefox profile: no first-run pages, telemetry, updates,
/// background network checks or system proxy, and no OS root store (the profile's NSS database
/// with the test CA is the only addition to Firefox's own roots). Firefox turns HTTP/3 off for a
/// server whose chain ends at a root that is not built in
/// (`network.http.http3.disable_when_third_party_roots_found`), which is exactly the test CA, so the
/// WebTransport row would never reach the endpoint: the pref is off in this throwaway profile only.
/// Certificate validation is unchanged.
const FIREFOX_PREFS: &str = r#"user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("browser.aboutwelcome.enabled", false);
user_pref("startup.homepage_welcome_url", "about:blank");
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("datareporting.healthreport.uploadEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("app.update.disabledForTesting", true);
user_pref("app.normandy.enabled", false);
user_pref("network.proxy.type", 0);
user_pref("network.captive-portal-service.enabled", false);
user_pref("network.connectivity-service.enabled", false);
user_pref("browser.safebrowsing.malware.enabled", false);
user_pref("browser.safebrowsing.phishing.enabled", false);
user_pref("browser.safebrowsing.downloads.enabled", false);
user_pref("security.enterprise_roots.enabled", false);
user_pref("network.webtransport.enabled", true);
user_pref("network.webtransport.datagrams.enabled", true);
user_pref("network.http.http3.disable_when_third_party_roots_found", false);
"#;

fn certutil_run(certutil: &Path, args: &[&str]) -> std::io::Result<()> {
    let status = Command::new(certutil)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "certutil {args:?} failed: {status}"
        )))
    }
}

/// Headless Chrome at `chrome` (with `libs` as `LD_LIBRARY_PATH` when given), a throwaway profile
/// under `profile`, trusting exactly the key of `spki_pin`, the `extra` flags, opening `url`.
fn chrome_command(
    chrome: &Path,
    libs: Option<&str>,
    spki_pin: &str,
    profile: &Path,
    extra: &[String],
    url: &str,
) -> Command {
    let mut command = Command::new(chrome);
    command
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
        ])
        .arg(format!("--ignore-certificate-errors-spki-list={spki_pin}"))
        .arg(format!("--user-data-dir={}", profile.join("user-data").display()))
        .args(extra)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(libs) = libs {
        command.env("LD_LIBRARY_PATH", libs);
    }
    command
}
