// SPDX-License-Identifier: MPL-2.0
//! Windows Authenticode signing for `regia package --platform windows --sign` (ADR-10416).
//!
//! The command lines below are the ones `regia package` runs. `signtool` (Windows) takes the
//! PKCS#12 password as `/p`. `osslsigncode` (Linux) reads it from a file named by `-readpass`, so
//! the password is not an argument. Printed command lines substitute `$REGIA_WINDOWS_CERT` and
//! `$REGIA_WINDOWS_CERT_PASSWORD` and never contain the values.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

/// Environment variable: PKCS#12 certificate path.
pub const CERT_ENV: &str = "REGIA_WINDOWS_CERT";
/// Environment variable: PKCS#12 password. Never written to a log, a report or git.
pub const PASSWORD_ENV: &str = "REGIA_WINDOWS_CERT_PASSWORD";
/// Environment variable: optional RFC 3161 timestamp URL.
pub const TIMESTAMP_ENV: &str = "REGIA_WINDOWS_TIMESTAMP_URL";
/// RFC 3161 URL used when none is configured. Override with [`TIMESTAMP_ENV`].
pub const DEFAULT_TIMESTAMP_URL: &str = "http://timestamp.digicert.com";

/// `--sign` with no certificate path or no password.
pub const CODE_CERT_MISSING: &str = "windows_sign_cert_missing";
/// The certificate path is set but the file cannot be read.
pub const CODE_CERT_UNREADABLE: &str = "windows_sign_cert_unreadable";
/// `signtool` or `osslsigncode` is not on `PATH`.
pub const CODE_TOOL_MISSING: &str = "windows_sign_tool_missing";
/// The signer exited with an error.
pub const CODE_SIGN_FAILED: &str = "windows_sign_failed";
/// The package has no usable Authenticode signature after signing.
pub const CODE_VERIFY_FAILED: &str = "windows_sign_verify_failed";
/// `--sign` on a platform other than Windows.
pub const CODE_PLATFORM: &str = "windows_sign_platform";
/// The signature is present but the signer subject or thumbprint could not be read.
pub const CODE_IDENTITY_UNREADABLE: &str = "windows_sign_identity_unreadable";
/// An `env:VAR` timestamp URL is unset.
pub const CODE_TIMESTAMP_MISSING: &str = "windows_sign_timestamp_missing";

/// A Windows signing error. `code` is the stable lowercase token `--json` reports.
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct SignError {
    /// Stable code, one of the `CODE_*` constants.
    pub code: &'static str,
    /// What went wrong. Never includes a certificate password or a certificate path value.
    pub message: String,
}

impl SignError {
    /// An error with `code`.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// One signer or verifier invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignArgv {
    /// Program name (`signtool` or `osslsigncode`).
    pub program: String,
    /// Arguments, in order. A signtool password is one argument; an osslsigncode password is not.
    pub args: Vec<String>,
}

impl SignArgv {
    /// Program plus arguments, the exact vector a test pins.
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        let mut all = Vec::with_capacity(1 + self.args.len());
        all.push(self.program.clone());
        all.extend(self.args.clone());
        all
    }

    /// A command line safe to print: certificate path and password become `$VAR`.
    #[must_use]
    pub fn printed(&self, material: &SignMaterial) -> String {
        let mut parts = Vec::with_capacity(1 + self.args.len());
        parts.push(shell_token(&self.program));
        for arg in &self.args {
            if !material.cert_path.is_empty() && arg == &material.cert_path {
                parts.push(format!("${}", material.cert_var));
            } else if !material.password.is_empty() && arg == &material.password {
                parts.push(format!("${}", material.password_var));
            } else {
                parts.push(shell_token(arg));
            }
        }
        parts.join(" ")
    }

    fn command(&self) -> Command {
        let mut cmd = regia_core::program::command_at(&self.program);
        cmd.args(self.args.iter());
        cmd
    }
}

/// Resolved certificate material. `Debug` redacts the password.
pub struct SignMaterial {
    /// PKCS#12 path.
    pub cert_path: String,
    /// PKCS#12 password. Not shown by [`Debug`].
    pub password: String,
    /// RFC 3161 timestamp URL.
    pub timestamp_url: String,
    /// Environment variable name printed in place of [`Self::cert_path`].
    pub cert_var: String,
    /// Environment variable name printed in place of [`Self::password`].
    pub password_var: String,
}

impl fmt::Debug for SignMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignMaterial")
            .field("cert_path", &self.cert_path)
            .field("password", &"[redacted]")
            .field("timestamp_url", &self.timestamp_url)
            .field("cert_var", &self.cert_var)
            .field("password_var", &self.password_var)
            .finish()
    }
}

/// Certificate settings from `[platforms.windows]` or the command. Empty specs use the environment.
#[derive(Default)]
pub struct WindowsSignSettings {
    /// `env:VAR` or a PKCS#12 path. Empty means `env:REGIA_WINDOWS_CERT`.
    pub cert_spec: String,
    /// `env:VAR` or a password. Empty means `env:REGIA_WINDOWS_CERT_PASSWORD`.
    pub password_spec: String,
    /// RFC 3161 URL, `env:VAR`, or empty for [`DEFAULT_TIMESTAMP_URL`] (unless [`TIMESTAMP_ENV`] is set).
    pub timestamp_spec: String,
}

impl fmt::Debug for WindowsSignSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let password = if self.password_spec.is_empty() || self.password_spec.trim().starts_with("env:") {
            self.password_spec.as_str()
        } else {
            "[redacted]"
        };
        f.debug_struct("WindowsSignSettings")
            .field("cert_spec", &self.cert_spec)
            .field("password_spec", &password)
            .field("timestamp_spec", &self.timestamp_spec)
            .finish()
    }
}

/// Signer subject and SHA-1 thumbprint recorded in `build_info.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerIdentity {
    /// Certificate subject (distinguished name).
    pub subject: String,
    /// SHA-1 thumbprint, uppercase hexadecimal, no separators.
    pub thumbprint: String,
}

/// `signtool sign` arguments. The password is the `/p` argument (the tool requires it).
#[must_use]
pub fn signtool_sign_argv(exe: &str, material: &SignMaterial) -> SignArgv {
    SignArgv {
        program: "signtool".to_string(),
        args: vec![
            "sign".to_string(),
            "/fd".to_string(),
            "sha256".to_string(),
            "/td".to_string(),
            "sha256".to_string(),
            "/tr".to_string(),
            material.timestamp_url.clone(),
            "/f".to_string(),
            material.cert_path.clone(),
            "/p".to_string(),
            material.password.clone(),
            exe.to_string(),
        ],
    }
}

/// `osslsigncode sign` arguments. `password_file` is a path; the password itself is not an argument.
#[must_use]
pub fn osslsigncode_sign_argv(
    exe: &str,
    material: &SignMaterial,
    password_file: &str,
    signed_out: &str,
) -> SignArgv {
    SignArgv {
        program: "osslsigncode".to_string(),
        args: vec![
            "sign".to_string(),
            "-pkcs12".to_string(),
            material.cert_path.clone(),
            "-readpass".to_string(),
            password_file.to_string(),
            "-h".to_string(),
            "sha256".to_string(),
            "-ts".to_string(),
            material.timestamp_url.clone(),
            "-in".to_string(),
            exe.to_string(),
            "-out".to_string(),
            signed_out.to_string(),
        ],
    }
}

/// `signtool verify /pa /v`.
#[must_use]
pub fn signtool_verify_argv(exe: &str) -> SignArgv {
    SignArgv {
        program: "signtool".to_string(),
        args: vec![
            "verify".to_string(),
            "/pa".to_string(),
            "/v".to_string(),
            exe.to_string(),
        ],
    }
}

/// `osslsigncode verify -in`.
#[must_use]
pub fn osslsigncode_verify_argv(exe: &str) -> SignArgv {
    SignArgv {
        program: "osslsigncode".to_string(),
        args: vec!["verify".to_string(), "-in".to_string(), exe.to_string()],
    }
}

/// `osslsigncode verify -CAfile <pem> -in`. The password is not an argument.
#[must_use]
pub fn osslsigncode_verify_ca_argv(exe: &str, ca_pem: &str) -> SignArgv {
    SignArgv {
        program: "osslsigncode".to_string(),
        args: vec![
            "verify".to_string(),
            "-CAfile".to_string(),
            ca_pem.to_string(),
            "-in".to_string(),
            exe.to_string(),
        ],
    }
}

/// Resolve certificate path, password and timestamp URL.
///
/// Empty `cert_spec` / `password_spec` mean `env:REGIA_WINDOWS_CERT` and
/// `env:REGIA_WINDOWS_CERT_PASSWORD`. An empty timestamp spec uses [`TIMESTAMP_ENV`] when set,
/// otherwise [`DEFAULT_TIMESTAMP_URL`]. `env:VAR` that is unset is an error: a missing certificate
/// or password is [`CODE_CERT_MISSING`]; a missing timestamp variable is [`CODE_TIMESTAMP_MISSING`].
pub fn resolve_material(
    cert_spec: &str,
    password_spec: &str,
    timestamp_spec: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SignMaterial, SignError> {
    let cert = resolve_secret(cert_spec, CERT_ENV, env);
    let password = resolve_secret(password_spec, PASSWORD_ENV, env);
    if cert.value.is_none() || password.value.is_none() {
        let mut missing = Vec::new();
        if cert.value.is_none() {
            missing.push(cert.var_name);
        }
        if password.value.is_none() {
            missing.push(password.var_name);
        }
        return Err(SignError::new(
            CODE_CERT_MISSING,
            format!(
                "set {} (a PKCS#12 file and its password). Values stay in the environment and are not printed",
                missing.join(" and ")
            ),
        ));
    }
    let timestamp_url = resolve_timestamp(timestamp_spec, env)?;
    let (cert_path, password_value) = match (cert.value, password.value) {
        (Some(cert_path), Some(password_value)) => (cert_path, password_value),
        _ => {
            return Err(SignError::new(
                CODE_CERT_MISSING,
                "set the certificate path and password",
            ));
        }
    };
    Ok(SignMaterial {
        cert_path,
        password: password_value,
        timestamp_url,
        cert_var: cert.var_name,
        password_var: password.var_name,
    })
}

/// Timestamp URL printed by `--sign-dry-run`. An unset `env:VAR` is printed as `$VAR`.
#[must_use]
pub fn timestamp_label(spec: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let spec = spec.trim();
    if spec.is_empty() {
        return nonempty(env(TIMESTAMP_ENV)).unwrap_or_else(|| DEFAULT_TIMESTAMP_URL.to_string());
    }
    if let Some(var) = spec.strip_prefix("env:") {
        let var = var.trim();
        let var = if var.is_empty() { TIMESTAMP_ENV } else { var };
        if let Some(url) = nonempty(env(var)) {
            return url;
        }
        return format!("${var}");
    }
    spec.to_string()
}

/// Sign and verify lines for `--sign-dry-run`. `host_windows` selects `signtool` or `osslsigncode`.
#[must_use]
pub fn dry_run_lines(exe: &str, timestamp_url: &str, host_windows: bool) -> (String, String) {
    let material = SignMaterial {
        cert_path: "REGIA_CERT_PATH_SENTINEL".to_string(),
        password: "REGIA_PASSWORD_SENTINEL".to_string(),
        timestamp_url: if timestamp_url.is_empty() {
            DEFAULT_TIMESTAMP_URL.to_string()
        } else {
            timestamp_url.to_string()
        },
        cert_var: CERT_ENV.to_string(),
        password_var: PASSWORD_ENV.to_string(),
    };
    if host_windows {
        let sign = signtool_sign_argv(exe, &material).printed(&material);
        let verify = signtool_verify_argv(exe).printed(&material);
        (sign, verify)
    } else {
        let signed_out = format!("{exe}.signed");
        let sign = osslsigncode_sign_argv(exe, &material, "<password-file>", &signed_out).printed(&material);
        let verify = osslsigncode_verify_argv(exe).printed(&material);
        (sign, verify)
    }
}

/// Fail before a long cook when `--sign` cannot read its certificate.
pub fn require_configured(settings: &WindowsSignSettings) -> Result<(), SignError> {
    let material = resolve_material(
        &settings.cert_spec,
        &settings.password_spec,
        &settings.timestamp_spec,
        &process_env,
    )?;
    require_cert_file(&material)
}

/// Sign `exe` in place, verify the signature, and return the signer subject and thumbprint.
pub fn sign_exe(exe: &Path, settings: &WindowsSignSettings) -> Result<SignerIdentity, SignError> {
    sign_exe_with(exe, settings, &process_env)
}

/// [`sign_exe`] with an explicit environment, so tests do not read the process environment.
pub fn sign_exe_with(
    exe: &Path,
    settings: &WindowsSignSettings,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SignerIdentity, SignError> {
    let material = resolve_material(
        &settings.cert_spec,
        &settings.password_spec,
        &settings.timestamp_spec,
        env,
    )?;
    require_cert_file(&material)?;
    if !exe.is_file() {
        return Err(SignError::new(
            CODE_SIGN_FAILED,
            "the staged executable is missing, so it was not signed",
        ));
    }
    let exe_s = path_arg(exe);
    if cfg!(windows) {
        sign_with_signtool(&exe_s, &material)
    } else {
        sign_with_osslsigncode(exe, &exe_s, &material)
    }
}

/// Read a signer subject and thumbprint from signtool, openssl or `SUBJECT=` / `THUMBPRINT=` text.
#[must_use]
pub fn parse_signer_identity(text: &str) -> Option<SignerIdentity> {
    parse_labeled(text)
        .or_else(|| parse_openssl_x509(text))
        .or_else(|| parse_signtool_chain(text))
}

/// Whether verification text shows an Authenticode signature.
///
/// `Ok(true)` means the signature is present and the only problem named is a chain this machine
/// does not trust. `Ok(false)` means the verifier accepted the signature. A missing or invalid
/// signature is [`CODE_VERIFY_FAILED`].
///
/// signtool's summary `Number of files successfully Verified: 0` is a failed verify. That line
/// contains the words "successfully verified", and the count is what decides. WinVerifyTrust
/// `0x80096010` and the phrase "did not verify" are invalid signatures even when `Issued to:`
/// and `SHA1 hash:` are still readable. A chain that only says it is not trusted stays `Ok(true)`.
pub fn signature_present(exit_ok: bool, text: &str) -> Result<bool, SignError> {
    if hard_verify_failure(text) && !verify_success_text(text) {
        return Err(SignError::new(
            CODE_VERIFY_FAILED,
            "the file has no Authenticode signature",
        ));
    }
    let untrusted = text.to_ascii_lowercase().contains("not trusted");
    if exit_ok || verify_success_text(text) {
        return Ok(untrusted);
    }
    if untrusted && (parse_signer_identity(text).is_some() || thumbprint_hint(text)) {
        return Ok(true);
    }
    Err(SignError::new(
        CODE_VERIFY_FAILED,
        "the signer did not accept the signature",
    ))
}

fn shell_token(arg: &str) -> String {
    if arg.is_empty() || arg.contains(char::is_whitespace) {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

struct SecretSpec {
    value: Option<String>,
    var_name: String,
}

fn resolve_secret(spec: &str, default_var: &str, env: &dyn Fn(&str) -> Option<String>) -> SecretSpec {
    let spec = spec.trim();
    if spec.is_empty() {
        return SecretSpec {
            value: nonempty(env(default_var)),
            var_name: default_var.to_string(),
        };
    }
    if let Some(var) = spec.strip_prefix("env:") {
        let var = var.trim();
        let var = if var.is_empty() { default_var } else { var };
        return SecretSpec {
            value: nonempty(env(var)),
            var_name: var.to_string(),
        };
    }
    SecretSpec {
        value: Some(spec.to_string()),
        var_name: default_var.to_string(),
    }
}

fn resolve_timestamp(spec: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, SignError> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(nonempty(env(TIMESTAMP_ENV)).unwrap_or_else(|| DEFAULT_TIMESTAMP_URL.to_string()));
    }
    if let Some(var) = spec.strip_prefix("env:") {
        let var = var.trim();
        let var = if var.is_empty() { TIMESTAMP_ENV } else { var };
        return nonempty(env(var)).ok_or_else(|| {
            SignError::new(
                CODE_TIMESTAMP_MISSING,
                format!("timestamp URL environment variable {var} is unset or empty"),
            )
        });
    }
    Ok(spec.to_string())
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn require_cert_file(material: &SignMaterial) -> Result<(), SignError> {
    if Path::new(&material.cert_path).is_file() {
        Ok(())
    } else {
        Err(SignError::new(
            CODE_CERT_UNREADABLE,
            format!(
                "the certificate file named by {} cannot be read (the path is not printed)",
                material.cert_var
            ),
        ))
    }
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn scrub(text: &str, material: &SignMaterial) -> String {
    let mut out = text.to_string();
    if !material.password.is_empty() {
        out = out.replace(&material.password, "[redacted]");
    }
    if !material.cert_path.is_empty() {
        out = out.replace(&material.cert_path, "[redacted]");
    }
    out
}

fn clip(text: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.lines().take(30).enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let take: String = line.chars().take(200).collect();
        out.push_str(&take);
        if out.len() > 1000 {
            break;
        }
    }
    out
}

struct ToolOutput {
    exit_ok: bool,
    text: String,
}

fn spawn(argv: &SignArgv, material: &SignMaterial) -> Result<ToolOutput, SignError> {
    tracing::info!("running: {}", argv.printed(material));
    let out = match argv.command().stdin(Stdio::null()).output() {
        Ok(out) => out,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(SignError::new(
                CODE_TOOL_MISSING,
                format!(
                    "`{}` was not found on PATH. Windows uses signtool (the Windows SDK); a Linux build machine uses osslsigncode",
                    argv.program
                ),
            ));
        }
        Err(_) => {
            return Err(SignError::new(
                CODE_SIGN_FAILED,
                format!("cannot start `{}`", argv.program),
            ));
        }
    };
    let text = scrub(
        &format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        material,
    );
    Ok(ToolOutput {
        exit_ok: out.status.success(),
        text,
    })
}

fn run_sign(argv: &SignArgv, material: &SignMaterial) -> Result<(), SignError> {
    let out = spawn(argv, material)?;
    if out.exit_ok {
        Ok(())
    } else {
        Err(SignError::new(
            CODE_SIGN_FAILED,
            format!("`{}` failed.\n{}", argv.printed(material), clip(&out.text)),
        ))
    }
}

struct PasswordFile {
    path: PathBuf,
}

impl Drop for PasswordFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

static PASS_SEQ: AtomicU64 = AtomicU64::new(1);

fn write_password_file(dir: &Path, password: &str) -> Result<PasswordFile, SignError> {
    let n = PASS_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(".regia-sign-{}-{n}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path).map_err(|_| {
        SignError::new(
            CODE_SIGN_FAILED,
            "cannot create the password file for osslsigncode",
        )
    })?;
    if file
        .write_all(password.as_bytes())
        .and_then(|()| file.flush())
        .is_err()
    {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(SignError::new(
            CODE_SIGN_FAILED,
            "cannot write the password file for osslsigncode",
        ));
    }
    drop(file);
    Ok(PasswordFile { path })
}

fn finish_password_file(file: PasswordFile) -> Result<(), SignError> {
    let path = file.path.clone();
    drop(file);
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    if path.exists() {
        Err(SignError::new(
            CODE_SIGN_FAILED,
            "the password file could not be removed; the package was not finished",
        ))
    } else {
        Ok(())
    }
}

fn sign_with_signtool(exe_s: &str, material: &SignMaterial) -> Result<SignerIdentity, SignError> {
    let sign = signtool_sign_argv(exe_s, material);
    run_sign(&sign, material)?;
    let verify = signtool_verify_argv(exe_s);
    let out = spawn(&verify, material)?;
    let untrusted = accept_verify(&out)?;
    if untrusted {
        tracing::warn!(
            "Authenticode signature is present; this machine does not trust the certificate chain"
        );
    }
    identity_from(&out.text, material, None)
}

fn sign_with_osslsigncode(
    exe: &Path,
    exe_s: &str,
    material: &SignMaterial,
) -> Result<SignerIdentity, SignError> {
    let parent = exe.parent().unwrap_or_else(|| Path::new("."));
    let pass = write_password_file(parent, &material.password)?;
    let signed = PathBuf::from(format!("{exe_s}.signed"));
    let sign = osslsigncode_sign_argv(exe_s, material, &path_arg(&pass.path), &path_arg(&signed));
    let mut signed_guard = SignedTemp {
        path: signed.clone(),
        keep: false,
    };
    if let Err(err) = run_sign(&sign, material) {
        drop(pass);
        return Err(err);
    }
    if let Err(err) = replace_with_signed(&signed, exe) {
        drop(pass);
        return Err(err);
    }
    // Renamed onto the executable.
    signed_guard.keep = true;
    drop(signed_guard);
    let verify_text = match verify_ossl(exe_s, material, &pass) {
        Ok(text) => text,
        Err(err) => {
            drop(pass);
            return Err(err);
        }
    };
    let identity = identity_from(&verify_text, material, Some(&pass));
    finish_password_file(pass)?;
    identity
}

struct SignedTemp {
    path: PathBuf,
    keep: bool,
}

impl Drop for SignedTemp {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Puts the signed file in place of `exe` with one rename, which replaces the old file on every host. There is no
/// moment without an executable, and after an error `exe` is still the unsigned one.
fn replace_with_signed(signed: &Path, exe: &Path) -> Result<(), SignError> {
    if let Err(err) = fs::rename(signed, exe) {
        let _ = fs::remove_file(signed);
        return Err(SignError::new(
            CODE_SIGN_FAILED,
            format!("cannot replace the executable with the signed file: {err}"),
        ));
    }
    Ok(())
}

fn verify_ossl(exe_s: &str, material: &SignMaterial, pass: &PasswordFile) -> Result<String, SignError> {
    let first = spawn(&osslsigncode_verify_argv(exe_s), material)?;
    match signature_present(first.exit_ok, &first.text) {
        Ok(untrusted) => {
            if untrusted {
                tracing::warn!(
                    "Authenticode signature is present; this machine does not trust the certificate chain"
                );
            }
            Ok(first.text)
        }
        Err(err) => {
            if let Some(pem) = export_cert_pem(material, pass) {
                let second = spawn(&osslsigncode_verify_ca_argv(exe_s, &path_arg(&pem)), material);
                let _ = fs::remove_file(&pem);
                if let Ok(second) = second
                    && signature_present(second.exit_ok, &second.text).is_ok()
                {
                    tracing::warn!(
                        "Authenticode signature matches the signing certificate; this machine does not trust the chain"
                    );
                    return Ok(second.text);
                }
            }
            Err(SignError::new(
                err.code,
                format!("{}\n{}", err.message, clip(&first.text)),
            ))
        }
    }
}

fn accept_verify(out: &ToolOutput) -> Result<bool, SignError> {
    signature_present(out.exit_ok, &out.text)
        .map_err(|err| SignError::new(err.code, format!("{}\n{}", err.message, clip(&out.text))))
}

fn identity_from(
    verify_text: &str,
    material: &SignMaterial,
    pass: Option<&PasswordFile>,
) -> Result<SignerIdentity, SignError> {
    if let Some(identity) = parse_signer_identity(verify_text) {
        return Ok(identity);
    }
    if let Some(pass) = pass
        && let Some(identity) = openssl_identity(material, pass)
    {
        return Ok(identity);
    }
    if cfg!(windows)
        && let Some(identity) = powershell_identity(material)
    {
        return Ok(identity);
    }
    Err(SignError::new(
        CODE_IDENTITY_UNREADABLE,
        "the signature is present but the signer subject and thumbprint could not be read",
    ))
}

fn export_cert_pem(material: &SignMaterial, pass: &PasswordFile) -> Option<PathBuf> {
    let pem = PathBuf::from(format!("{}.pem", path_arg(&pass.path)));
    let ok = regia_core::program::command("openssl")
        .args([
            "pkcs12",
            "-in",
            &material.cert_path,
            "-nokeys",
            "-clcerts",
            "-passin",
        ])
        .arg(format!("file:{}", path_arg(&pass.path)))
        .args(["-out"])
        .arg(&pem)
        .stdin(Stdio::null())
        .output()
        .ok()
        .is_some_and(|out| out.status.success());
    (ok && pem.is_file()).then_some(pem)
}

fn openssl_identity(material: &SignMaterial, pass: &PasswordFile) -> Option<SignerIdentity> {
    let pem = export_cert_pem(material, pass)?;
    let out = regia_core::program::command("openssl")
        .args(["x509", "-in"])
        .arg(&pem)
        .args(["-noout", "-subject", "-fingerprint", "-sha1"])
        .stdin(Stdio::null())
        .output();
    let _ = fs::remove_file(&pem);
    let out = out.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_signer_identity(&scrub(&text, material))
}

fn powershell_identity(material: &SignMaterial) -> Option<SignerIdentity> {
    let script = "$cert = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $env:REGIA_SIGN_CERT_PATH, $env:REGIA_SIGN_CERT_PASSWORD\r\nWrite-Output ('SUBJECT=' + $cert.Subject)\r\nWrite-Output ('THUMBPRINT=' + $cert.Thumbprint)\r\n";
    let out = Command::new(regia_core::program::system_program(
        "WindowsPowerShell/v1.0/powershell.exe",
    ))
    .args(["-NoProfile", "-NonInteractive", "-Command", script])
    .env("REGIA_SIGN_CERT_PATH", &material.cert_path)
    .env("REGIA_SIGN_CERT_PASSWORD", &material.password)
    .stdin(Stdio::null())
    .output()
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = scrub(&String::from_utf8_lossy(&out.stdout), material);
    parse_signer_identity(&text)
}

fn parse_labeled(text: &str) -> Option<SignerIdentity> {
    let mut subject = None;
    let mut thumb = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("SUBJECT=") {
            let rest = rest.trim();
            if !rest.is_empty() {
                subject = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("THUMBPRINT=") {
            thumb = normalize_thumbprint(rest);
        }
    }
    Some(SignerIdentity {
        subject: subject?,
        thumbprint: thumb?,
    })
}

fn parse_signtool_chain(text: &str) -> Option<SignerIdentity> {
    let mut subject = None;
    let mut thumb = None;
    for line in text.lines() {
        let line = line.trim();
        if subject.is_none()
            && let Some(rest) = line.strip_prefix("Issued to:")
        {
            let rest = rest.trim();
            if !rest.is_empty() {
                subject = Some(rest.to_string());
            }
        }
        if subject.is_some()
            && thumb.is_none()
            && let Some(rest) = line.strip_prefix("SHA1 hash:")
        {
            thumb = normalize_thumbprint(rest);
        }
    }
    Some(SignerIdentity {
        subject: subject?,
        thumbprint: thumb?,
    })
}

fn parse_openssl_x509(text: &str) -> Option<SignerIdentity> {
    let mut subject = None;
    let mut thumb = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("subject=") {
            let rest = rest.trim();
            if !rest.is_empty() {
                subject = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("SHA1 Fingerprint=") {
            thumb = normalize_thumbprint(rest);
        }
    }
    Some(SignerIdentity {
        subject: subject?,
        thumbprint: thumb?,
    })
}

fn normalize_thumbprint(raw: &str) -> Option<String> {
    let hex: String = raw
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (hex.len() == 40).then_some(hex)
}

/// Integer after signtool's `Number of files successfully Verified:` summary.
///
/// The line is already lowercased by the caller. A count of zero is a failed verify. The words
/// "successfully verified" on that line are the summary, not the per-file success phrase.
fn verified_file_count(line: &str) -> Option<u64> {
    const MARKER: &str = "number of files successfully verified:";
    let rest = line.trim().split_once(MARKER)?.1.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let digits = &rest[..end];
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn verify_success_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut positive_count = false;
    for line in lower.lines() {
        if let Some(count) = verified_file_count(line) {
            // A zero summary vetoes every other success phrase in the same transcript.
            if count == 0 {
                return false;
            }
            positive_count = true;
        }
    }
    if positive_count {
        return true;
    }
    lower.lines().any(|line| {
        let trimmed = line.trim();
        // The summary line contains "successfully verified". Only its count is a success signal,
        // and a zero count already returned above.
        !trimmed.contains("number of files successfully verified:")
            && (trimmed.contains("successfully verified") || trimmed == "succeeded")
    }) || lower.contains("signature verification: ok")
}

fn hard_verify_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("no signature")
        || lower.contains("not signed")
        || lower.contains("signature verification: failed")
        || lower.contains("invalid signature")
        || lower.contains("did not verify")
        || lower.contains("0x80096010")
}

fn thumbprint_hint(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("sha1 hash") || lower.contains("sha1 fingerprint") || lower.contains("thumbprint=")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cret-not-for-logs";
    const CERT: &str = "/tmp/certs/throwaway.pfx";
    const EXE: &str = "C:/stage/Game.exe";
    const PASS_FILE: &str = "/tmp/regia-sign-pass";
    const SIGNED_OUT: &str = "C:/stage/Game.exe.signed";
    const TS: &str = "http://timestamp.example.test/rfc3161";
    const THUMB: &str = "AB12CD34EF567890AB12CD34EF567890AB12CD34";

    fn material() -> SignMaterial {
        SignMaterial {
            cert_path: CERT.to_string(),
            password: SECRET.to_string(),
            timestamp_url: TS.to_string(),
            cert_var: CERT_ENV.to_string(),
            password_var: PASSWORD_ENV.to_string(),
        }
    }

    fn no_secret(text: &str) {
        assert!(
            !text.contains(SECRET),
            "secret value leaked into printed command: {text}"
        );
        assert!(
            !text.contains(CERT),
            "certificate path leaked into printed command: {text}"
        );
    }

    /// The signed file replaces the executable in one rename. The executable never has another name in
    /// between, so a process killed at any point leaves either the unsigned or the signed file there.
    #[test]
    fn the_signed_file_replaces_the_executable_without_a_side_name() {
        let dir = regia_test_utils::unique_temp_dir("windows-sign-replace");
        let exe = dir.join("Game.exe");
        let signed = dir.join("Game.exe.signed");
        // The old side name is taken by a folder, so a swap that still moved the executable there fails.
        fs::create_dir_all(dir.join("Game.exe.unsigned/taken")).expect("side name");
        fs::write(&exe, b"unsigned").expect("exe");
        assert!(replace_with_signed(&signed, &exe).is_err(), "no signed file");
        assert_eq!(fs::read(&exe).expect("still there"), b"unsigned");
        fs::write(&signed, b"signed").expect("signed");
        replace_with_signed(&signed, &exe).unwrap_or_else(|err| panic!("{err:?}"));
        assert_eq!(fs::read(&exe).expect("replaced"), b"signed");
        assert!(!signed.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Exact argv for both signers. The printed form names the environment variables and never
    /// contains the password or the certificate path.
    #[test]
    fn windows_sign_command_line() {
        let material = material();

        let sign = signtool_sign_argv(EXE, &material);
        assert_eq!(
            sign.argv(),
            vec![
                "signtool", "sign", "/fd", "sha256", "/td", "sha256", "/tr", TS, "/f", CERT, "/p", SECRET,
                EXE,
            ]
        );
        let printed = sign.printed(&material);
        assert_eq!(
            printed,
            format!("signtool sign /fd sha256 /td sha256 /tr {TS} /f ${CERT_ENV} /p ${PASSWORD_ENV} {EXE}")
        );
        no_secret(&printed);
        assert!(printed.contains(&format!("${CERT_ENV}")), "{printed}");
        assert!(printed.contains(&format!("${PASSWORD_ENV}")), "{printed}");

        let ossl = osslsigncode_sign_argv(EXE, &material, PASS_FILE, SIGNED_OUT);
        assert_eq!(
            ossl.argv(),
            vec![
                "osslsigncode",
                "sign",
                "-pkcs12",
                CERT,
                "-readpass",
                PASS_FILE,
                "-h",
                "sha256",
                "-ts",
                TS,
                "-in",
                EXE,
                "-out",
                SIGNED_OUT,
            ]
        );
        for arg in ossl.argv() {
            assert!(!arg.contains(SECRET), "password in osslsigncode argv: {arg}");
        }
        let printed = ossl.printed(&material);
        assert_eq!(
            printed,
            format!(
                "osslsigncode sign -pkcs12 ${CERT_ENV} -readpass {PASS_FILE} -h sha256 -ts {TS} -in {EXE} -out {SIGNED_OUT}"
            )
        );
        no_secret(&printed);
        assert!(
            !printed.contains(&format!("${PASSWORD_ENV}")),
            "password variable is not an osslsigncode argument: {printed}"
        );

        assert_eq!(
            signtool_verify_argv(EXE).argv(),
            vec!["signtool", "verify", "/pa", "/v", EXE]
        );
        assert_eq!(
            osslsigncode_verify_argv(EXE).argv(),
            vec!["osslsigncode", "verify", "-in", EXE]
        );
        no_secret(&signtool_verify_argv(EXE).printed(&material));
        no_secret(&osslsigncode_verify_argv(EXE).printed(&material));

        let debug = format!("{material:?}");
        assert!(debug.contains("[redacted]"), "{debug}");
        assert!(!debug.contains(SECRET), "{debug}");
    }

    /// `--sign` with neither variable set names `windows_sign_cert_missing` and both variable
    /// names. A password that is set must not appear in the error.
    #[test]
    fn package_sign_without_env_fails_clearly() {
        let err = match resolve_material("", "", "", &|_| None) {
            Err(err) => err,
            Ok(_) => {
                panic!("windows_sign_cert_missing: expected an error when both variables are unset, got Ok")
            }
        };
        assert_eq!(err.code, CODE_CERT_MISSING);
        let shown = err.to_string();
        assert!(shown.starts_with("windows_sign_cert_missing:"), "{shown}");
        assert!(shown.contains(CERT_ENV), "{shown}");
        assert!(shown.contains(PASSWORD_ENV), "{shown}");
        assert!(!shown.contains(SECRET), "{shown}");

        let err = match resolve_material("", "", "", &|name| {
            (name == PASSWORD_ENV).then(|| SECRET.to_string())
        }) {
            Err(err) => err,
            Ok(_) => panic!(
                "windows_sign_cert_missing: expected an error when the certificate variable is unset, got Ok"
            ),
        };
        assert_eq!(err.code, CODE_CERT_MISSING);
        let shown = err.to_string();
        assert!(shown.contains(CERT_ENV), "{shown}");
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(
            !shown.contains(PASSWORD_ENV),
            "a set password variable is not a missing name: {shown}"
        );

        let err = match resolve_material("", "", "", &|name| (name == CERT_ENV).then(|| CERT.to_string())) {
            Err(err) => err,
            Ok(_) => panic!(
                "windows_sign_cert_missing: expected an error when the password variable is unset, got Ok"
            ),
        };
        assert_eq!(err.code, CODE_CERT_MISSING);
        let shown = err.to_string();
        assert!(shown.contains(PASSWORD_ENV), "{shown}");
        assert!(!shown.contains(CERT), "{shown}");
    }

    #[test]
    fn resolved_material_keeps_the_password_out_of_debug_and_uses_the_default_timestamp() {
        let material = resolve_material("", "", "", &|name| match name {
            CERT_ENV => Some(CERT.to_string()),
            PASSWORD_ENV => Some(SECRET.to_string()),
            _ => None,
        })
        .expect("both variables set");
        assert_eq!(material.cert_path, CERT);
        assert_eq!(material.password, SECRET);
        assert_eq!(material.timestamp_url, DEFAULT_TIMESTAMP_URL);
        let debug = format!("{material:?}");
        assert!(debug.contains("[redacted]"), "{debug}");
        assert!(!debug.contains(SECRET), "{debug}");

        let over = resolve_material("", "", "", &|name| match name {
            CERT_ENV => Some(CERT.to_string()),
            PASSWORD_ENV => Some(SECRET.to_string()),
            TIMESTAMP_ENV => Some(TS.to_string()),
            _ => None,
        })
        .expect("timestamp override");
        assert_eq!(over.timestamp_url, TS);
    }

    #[test]
    fn a_named_timestamp_variable_must_be_set() {
        let err = resolve_material(
            "env:REGIA_WINDOWS_CERT",
            "env:REGIA_WINDOWS_CERT_PASSWORD",
            "env:REGIA_TS_URL",
            &|name| match name {
                CERT_ENV => Some(CERT.to_string()),
                PASSWORD_ENV => Some(SECRET.to_string()),
                _ => None,
            },
        )
        .expect_err("missing timestamp variable");
        assert_eq!(err.code, CODE_TIMESTAMP_MISSING);
        let shown = err.to_string();
        assert!(shown.contains("REGIA_TS_URL"), "{shown}");
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(!shown.contains(CERT), "{shown}");
    }

    #[test]
    fn signer_identity_parses_signtool_openssl_and_labeled_lines() {
        let spaced = "AB 12 CD 34 EF 56 78 90 AB 12 CD 34 EF 56 78 90 AB 12 CD 34";
        let signtool =
            format!("Issued to: Regia Sign Test\nSHA1 hash: {spaced}\nIssued to: Other\nSHA1 hash: FFFF\n");
        let id = parse_signer_identity(&signtool).expect("signtool");
        assert_eq!(id.subject, "Regia Sign Test");
        assert_eq!(id.thumbprint, THUMB);

        let openssl = format!(
            "subject=CN = Regia Sign Test\nSHA1 Fingerprint={}\n",
            THUMB.chars().enumerate().fold(String::new(), |mut acc, (i, c)| {
                if i > 0 && i.is_multiple_of(2) {
                    acc.push(':');
                }
                acc.push(c);
                acc
            })
        );
        let id = parse_signer_identity(&openssl).expect("openssl");
        assert_eq!(id.subject, "CN = Regia Sign Test");
        assert_eq!(id.thumbprint, THUMB);

        let labeled = format!("SUBJECT=CN=Regia Sign Test\nTHUMBPRINT={THUMB}\n");
        let id = parse_signer_identity(&labeled).expect("labeled");
        assert_eq!(id.subject, "CN=Regia Sign Test");
        assert_eq!(id.thumbprint, THUMB);
        assert!(parse_signer_identity("Issued to: Nobody\n").is_none());
    }

    #[test]
    fn verify_text_accepts_a_signature_and_refuses_a_missing_one() {
        assert!(
            !signature_present(true, "Successfully verified: Game.exe").expect("ok"),
            "a successful verify is not an untrusted chain"
        );
        let untrusted = format!(
            "Issued to: Regia Sign Test\nSHA1 hash: {THUMB}\nA certificate chain processed, but terminated in a root certificate which is not trusted by the trust provider.\n"
        );
        assert!(
            signature_present(false, &untrusted).expect("untrusted"),
            "an untrusted chain with a subject is still a signature"
        );
        assert!(
            !signature_present(false, "Signature verification: ok\nSucceeded\n").expect("ossl"),
            "osslsigncode success is not an untrusted chain"
        );
        let missing = signature_present(false, "SignTool Error: No signature found.").expect_err("missing");
        assert_eq!(missing.code, CODE_VERIFY_FAILED);
        let failed = signature_present(false, "Signature verification: failed").expect_err("failed");
        assert_eq!(failed.code, CODE_VERIFY_FAILED);
    }

    /// signtool's own summary line is `Number of files successfully Verified: 0` on a failed
    /// verify (public transcripts of `signtool verify /pa /v`). That line contains "successfully
    /// verified", and the count is zero. A missing signature must be `windows_sign_verify_failed`.
    /// A verify that prints the certificate chain and then "did not verify" must be the same,
    /// because the chain is still readable: accepting the text would record a signer for an
    /// exe whose signature did not verify. An untrusted chain, with no invalid-signature line,
    /// stays a present signature.
    #[test]
    fn signtool_zero_verified_count_is_not_a_successful_signature() {
        let broken = format!(
            "\
Signing Certificate Chain:\n\
    Issued to: Regia Sign Test\n\
    Issued by: Regia Sign Test\n\
    SHA1 hash: {THUMB}\n\
\n\
SignTool Error: WinVerifyTrust returned error: 0x80096010\n\
        The digital signature of the object did not verify.\n\
\n\
Number of files successfully Verified: 0\n\
Number of warnings: 0\n\
Number of errors: 1\n"
        );
        assert!(
            parse_signer_identity(&broken).is_some(),
            "the chain is readable, so an Ok from signature_present would record a signer"
        );
        let broken =
            signature_present(false, &broken).expect_err("a signature that did not verify is refused");
        assert_eq!(broken.code, CODE_VERIFY_FAILED);

        let missing = "\
SignTool Error: No signature found.\n\
\n\
Number of files successfully Verified: 0\n\
Number of warnings: 0\n\
Number of errors: 1\n";
        let missing = signature_present(false, missing).expect_err("zero verified files is not a signature");
        assert_eq!(missing.code, CODE_VERIFY_FAILED);

        let untrusted = format!(
            "\
Issued to: Regia Sign Test\n\
SHA1 hash: {THUMB}\n\
SignTool Error: A certificate chain processed, but terminated in a root \
certificate which is not trusted by the trust provider.\n\
Number of files successfully Verified: 0\n\
Number of errors: 1\n"
        );
        assert!(
            signature_present(false, &untrusted).expect("untrusted chain"),
            "an untrusted chain with no invalid-signature line is still a signature"
        );
    }

    /// A zero count vetoes a real "Successfully verified" line in the same transcript. A positive
    /// count is a success. "did not verify" / `0x80096010` is a failure even with no summary line.
    #[test]
    fn signtool_verified_count_distinguishes_zero_from_a_real_success() {
        let vetoed = "\
Successfully verified: Game.exe\n\
Number of files successfully Verified: 0\n\
Number of errors: 1\n";
        let vetoed = signature_present(false, vetoed).expect_err("a zero count vetoes the success phrase");
        assert_eq!(vetoed.code, CODE_VERIFY_FAILED);

        let bare = "\
SignTool Error: WinVerifyTrust returned error: 0x80096010\n\
        The digital signature of the object did not verify.\n";
        let bare = signature_present(false, bare).expect_err("did not verify");
        assert_eq!(bare.code, CODE_VERIFY_FAILED);

        let signed = "\
Successfully verified: Game.exe\n\
Number of files successfully Verified: 1\n\
Number of errors: 0\n";
        assert!(
            !signature_present(false, signed).expect("one verified file"),
            "a positive verified count is a signature this machine accepted"
        );
    }

    #[test]
    fn dry_run_lines_name_variables_and_hide_sentinels() {
        let (sign, verify) = dry_run_lines(EXE, TS, false);
        assert!(sign.contains("osslsigncode"), "{sign}");
        assert!(sign.contains(&format!("${CERT_ENV}")), "{sign}");
        assert!(sign.contains("<password-file>"), "{sign}");
        assert!(!sign.contains("REGIA_PASSWORD_SENTINEL"), "{sign}");
        assert!(!sign.contains("REGIA_CERT_PATH_SENTINEL"), "{sign}");
        assert!(sign.contains(TS), "{sign}");
        assert_eq!(verify, format!("osslsigncode verify -in {EXE}"));
        let (sign, _) = dry_run_lines(EXE, TS, true);
        assert!(sign.starts_with("signtool sign "), "{sign}");
        assert!(sign.contains(&format!("${PASSWORD_ENV}")), "{sign}");
        assert!(!sign.contains("REGIA_PASSWORD_SENTINEL"), "{sign}");
    }

    #[test]
    fn ca_verify_argv_has_no_password() {
        let argv = osslsigncode_verify_ca_argv(EXE, "/tmp/ca.pem");
        assert_eq!(
            argv.argv(),
            vec!["osslsigncode", "verify", "-CAfile", "/tmp/ca.pem", "-in", EXE]
        );
        assert!(argv.argv().iter().all(|arg| !arg.contains(SECRET)));
    }

    /// Round-trip through the real signer when `REGIA_WINDOWS_SIGN_LIVE=1`. Otherwise it returns
    /// without sleeping or touching the network. The throwaway certificate is removed afterwards.
    #[test]
    fn windows_sign_live_roundtrip() {
        if std::env::var("REGIA_WINDOWS_SIGN_LIVE").ok().as_deref() != Some("1") {
            return;
        }
        let dir = regia_test_utils::unique_temp_dir("windows-sign-live");
        let _cleanup = LiveCleanup { dir: dir.clone() };
        let pass = "live-test-pass";
        let pass_file = dir.join("pass.txt");
        fs::write(&pass_file, pass).expect("password file");
        let cert_pem = dir.join("cert.pem");
        let key_pem = dir.join("key.pem");
        let pfx = dir.join("cert.pfx");
        let req = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-keyout",
                &path_arg(&key_pem),
                "-out",
                &path_arg(&cert_pem),
                "-days",
                "1",
                "-nodes",
                "-subj",
                "/CN=Regia Sign Test",
            ])
            .status()
            .expect("openssl req");
        assert!(req.success(), "openssl req failed");
        let exported = Command::new("openssl")
            .args([
                "pkcs12",
                "-export",
                "-out",
                &path_arg(&pfx),
                "-inkey",
                &path_arg(&key_pem),
                "-in",
                &path_arg(&cert_pem),
                "-passout",
                &format!("file:{}", path_arg(&pass_file)),
            ])
            .status()
            .expect("openssl pkcs12");
        assert!(exported.success(), "openssl pkcs12 failed");
        let exe = write_tiny_pe(&dir).expect("a PE compiler (x86_64-w64-mingw32-gcc) is required");
        let settings = WindowsSignSettings {
            cert_spec: path_arg(&pfx),
            password_spec: pass.to_string(),
            timestamp_spec: String::new(),
        };
        let result = sign_exe_with(&exe, &settings, &|_| None);
        if let Err(err) = &result {
            let shown = err.to_string();
            assert!(!shown.contains(pass), "{shown}");
        }
        let identity = result.expect("live sign");
        assert!(
            identity.subject.contains("Regia Sign Test"),
            "{}",
            identity.subject
        );
        assert_eq!(identity.thumbprint.len(), 40);
        assert!(identity.thumbprint.chars().all(|c| c.is_ascii_hexdigit()));
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                assert!(
                    !name.starts_with(".regia-sign-"),
                    "password file left behind: {name}"
                );
            }
        }
        let _ = fs::remove_file(&pfx);
        let _ = fs::remove_file(&key_pem);
        let _ = fs::remove_file(&cert_pem);
        let _ = fs::remove_file(&pass_file);
    }

    struct LiveCleanup {
        dir: PathBuf,
    }

    impl Drop for LiveCleanup {
        fn drop(&mut self) {
            if let Ok(entries) = fs::read_dir(&self.dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with(".regia-sign-")
                        || name.ends_with(".pfx")
                        || name.ends_with(".pem")
                        || name == "pass.txt"
                    {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn write_tiny_pe(dir: &Path) -> Option<PathBuf> {
        let source = dir.join("tiny.c");
        fs::write(&source, "int main(void){return 0;}\n").ok()?;
        let exe = dir.join("game.exe");
        for cc in ["x86_64-w64-mingw32-gcc", "x86_64-w64-mingw32-cc"] {
            let ok = Command::new(cc)
                .arg("-o")
                .arg(&exe)
                .arg(&source)
                .status()
                .is_ok_and(|status| status.success());
            if ok && exe.is_file() {
                return Some(exe);
            }
        }
        None
    }
}
