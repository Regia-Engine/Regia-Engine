// SPDX-License-Identifier: MPL-2.0
//! Offline check of a sigstore bundle over the digest list.
//!
//! The bundle holds a short-lived signing certificate, a signature and a transparency log entry. The check
//! follows the public sigstore client description:
//!
//! 1. the log's key, from the trust root, signed the entry's body, index and time (the signed entry
//!    timestamp);
//! 2. that body names the digest of the list, the same signature and the same certificate;
//! 3. the certificate chains to a certificate authority of the trust root and was valid at the logged time,
//!    for code signing;
//! 4. the certificate's identity and issuer are the pinned ones;
//! 5. the certificate's key signed the list.
//!
//! Not checked: the certificate transparency timestamp inside the certificate and the log's inclusion proof.
//! Bundles without a signed entry timestamp are refused.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ring::digest::{SHA256, digest};
use ring::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use rustls_pki_types::{CertificateDer, SignatureVerificationAlgorithm, TrustAnchor, UnixTime};
use serde::Deserialize;
use webpki::{EndEntityCert, KeyUsage, anchor_from_trusted_cert};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::{FromDer as _, X509Certificate};

use crate::PinError;
use crate::list::hex;

/// `id-kp-codeSigning` (1.3.6.1.5.5.7.3.3) as DER content bytes.
const CODE_SIGNING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03];
/// The certificate extension with the identity provider's URL, as a DER string.
const ISSUER_V2: &str = "1.3.6.1.4.1.57264.1.8";
/// The older form of the same extension: the URL's bytes with no DER wrapper.
const ISSUER_V1: &str = "1.3.6.1.4.1.57264.1.1";
/// DER header of a P-256 `SubjectPublicKeyInfo`; the 65-byte uncompressed point follows.
const P256_SPKI_HEADER: &[u8] = &[
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
    0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];
const CERTIFICATE_ALGORITHMS: &[&dyn SignatureVerificationAlgorithm] = &[
    webpki::ring::ECDSA_P256_SHA256,
    webpki::ring::ECDSA_P256_SHA384,
    webpki::ring::ECDSA_P384_SHA256,
    webpki::ring::ECDSA_P384_SHA384,
];

/// The signer a digest list must have, with everything needed to check it offline.
#[derive(Clone, Copy, Debug)]
pub struct PinnedSigner<'a> {
    /// The sigstore `trusted_root.json`: certificate authorities and transparency log keys.
    pub trusted_root: &'a str,
    /// The sigstore bundle over the list, or `None` when it was not signed.
    pub bundle: Option<&'a str>,
    /// The certificate's subject alternative name: an email address or a workflow URI.
    pub identity: &'a str,
    /// The URL of the identity provider that vouched for the identity.
    pub issuer: &'a str,
}

impl PinnedSigner<'_> {
    /// Checks that this signer signed exactly `artifact`.
    ///
    /// # Errors
    /// [`PinError::SignatureMissing`], [`PinError::TrustRoot`] or [`PinError::Signature`].
    pub fn verify(&self, artifact: &[u8]) -> Result<(), PinError> {
        let bundle = self
            .bundle
            .filter(|text| !text.trim().is_empty())
            .ok_or(PinError::SignatureMissing)?;
        let root: TrustedRoot =
            serde_json::from_str(self.trusted_root).map_err(|e| PinError::TrustRoot(e.to_string()))?;
        let bundle: Bundle =
            serde_json::from_str(bundle).map_err(|e| bad(format!("the bundle does not parse: {e}")))?;
        let leaf = bundle.leaf()?;
        let signature = decode(&bundle.message_signature.signature, "the signature")?;
        let entry = match bundle.verification_material.tlog_entries.as_slice() {
            [entry] => entry,
            entries => return Err(bad(format!("expected one log entry, found {}", entries.len()))),
        };
        let signed_at = entry.integrated_time.get()?;
        entry.verify_timestamp(&root, signed_at)?;
        entry.verify_body(artifact, &signature, &leaf)?;
        verify_certificate(&root, &leaf, signed_at, artifact, &signature)?;
        self.verify_identity(&leaf)
    }

    fn verify_identity(&self, leaf: &[u8]) -> Result<(), PinError> {
        let (_, certificate) = X509Certificate::from_der(leaf)
            .map_err(|e| bad(format!("the certificate does not parse: {e}")))?;
        let names = certificate
            .subject_alternative_name()
            .map_err(|e| bad(format!("the certificate's identity does not parse: {e}")))?
            .map(|extension| &extension.value.general_names);
        let identity_matches = names.into_iter().flatten().any(|name| match name {
            GeneralName::URI(value) | GeneralName::RFC822Name(value) => *value == self.identity,
            _ => false,
        });
        if !identity_matches {
            return Err(bad(format!(
                "it was not made by the pinned identity {}",
                self.identity
            )));
        }
        let extension = |oid: &str| {
            certificate
                .extensions()
                .iter()
                .find(|extension| extension.oid.to_id_string() == oid)
                .map(|extension| extension.value)
        };
        let issuer = match extension(ISSUER_V2) {
            Some(value) => der_utf8(value),
            None => extension(ISSUER_V1),
        };
        if issuer != Some(self.issuer.as_bytes()) {
            return Err(bad(format!(
                "its identity does not come from the pinned issuer {}",
                self.issuer
            )));
        }
        Ok(())
    }
}

fn verify_certificate(
    root: &TrustedRoot,
    leaf: &[u8],
    signed_at: i64,
    artifact: &[u8],
    signature: &[u8],
) -> Result<(), PinError> {
    let mut roots = Vec::new();
    let mut intermediates = Vec::new();
    for authority in &root.certificate_authorities {
        if !authority.valid_for.contains(signed_at)? {
            continue;
        }
        let mut chain = Vec::new();
        for certificate in &authority.cert_chain.certificates {
            chain.push(CertificateDer::from(root_bytes(&certificate.raw_bytes)?));
        }
        // The chain runs from the issuing certificate to the self-signed root.
        roots.extend(chain.pop());
        intermediates.extend(chain);
    }
    let anchors: Vec<TrustAnchor<'_>> = roots
        .iter()
        .map(|der| anchor_from_trusted_cert(der).map_err(|e| PinError::TrustRoot(e.to_string())))
        .collect::<Result<_, _>>()?;
    let leaf = CertificateDer::from(leaf);
    let certificate =
        EndEntityCert::try_from(&leaf).map_err(|e| bad(format!("the certificate does not parse: {e}")))?;
    let seconds = u64::try_from(signed_at).map_err(|_| bad("the logged time is negative"))?;
    certificate
        .verify_for_usage(
            CERTIFICATE_ALGORITHMS,
            &anchors,
            &intermediates,
            UnixTime::since_unix_epoch(Duration::from_secs(seconds)),
            KeyUsage::required(CODE_SIGNING),
            None,
            None,
        )
        .map_err(|e| {
            bad(format!(
                "the certificate does not chain to the pinned trust root: {e}"
            ))
        })?;
    // The certificate's key type selects the algorithm; a wrong one fails like a wrong signature.
    let signed = [webpki::ring::ECDSA_P256_SHA256, webpki::ring::ECDSA_P384_SHA384]
        .into_iter()
        .any(|algorithm| {
            certificate
                .verify_signature(algorithm, artifact, signature)
                .is_ok()
        });
    if signed {
        Ok(())
    } else {
        Err(bad("the certificate's key did not sign this list"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrustedRoot {
    tlogs: Vec<TransparencyLog>,
    certificate_authorities: Vec<CertificateAuthority>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransparencyLog {
    public_key: LogKey,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogKey {
    raw_bytes: String,
    #[serde(default)]
    valid_for: Validity,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CertificateAuthority {
    cert_chain: CertificateChain,
    #[serde(default)]
    valid_for: Validity,
}

#[derive(Deserialize)]
struct CertificateChain {
    certificates: Vec<RawCertificate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCertificate {
    raw_bytes: String,
}

/// A validity range; an absent end is open.
#[derive(Default, Deserialize)]
struct Validity {
    start: Option<String>,
    end: Option<String>,
}

impl Validity {
    fn contains(&self, at: i64) -> Result<bool, PinError> {
        let bound = |text: &Option<String>| {
            text.as_deref()
                .map(|text| {
                    unix_seconds(text).ok_or_else(|| PinError::TrustRoot(format!("{text} is not a UTC time")))
                })
                .transpose()
        };
        Ok(bound(&self.start)?.is_none_or(|start| at >= start)
            && bound(&self.end)?.is_none_or(|end| at <= end))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bundle {
    verification_material: VerificationMaterial,
    message_signature: MessageSignature,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerificationMaterial {
    certificate: Option<RawCertificate>,
    /// Where bundles before version 0.3 keep the certificate; the first one signs.
    x509_certificate_chain: Option<CertificateChain>,
    #[serde(default)]
    tlog_entries: Vec<LogEntry>,
}

#[derive(Deserialize)]
struct MessageSignature {
    signature: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogEntry {
    log_index: Integer,
    integrated_time: Integer,
    inclusion_promise: Option<InclusionPromise>,
    canonicalized_body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InclusionPromise {
    signed_entry_timestamp: String,
}

/// Protobuf JSON writes a 64-bit integer as a string; a number is accepted too.
#[derive(Deserialize)]
#[serde(untagged)]
enum Integer {
    Text(String),
    Number(i64),
}

impl Integer {
    fn get(&self) -> Result<i64, PinError> {
        match self {
            Self::Number(value) => Ok(*value),
            Self::Text(text) => text.parse().map_err(|_| bad(format!("{text} is not an integer"))),
        }
    }
}

impl Bundle {
    fn leaf(&self) -> Result<Vec<u8>, PinError> {
        let material = &self.verification_material;
        let chain = material.x509_certificate_chain.as_ref();
        let certificate = material
            .certificate
            .as_ref()
            .or_else(|| chain.and_then(|chain| chain.certificates.first()))
            .ok_or_else(|| bad("the bundle has no certificate"))?;
        decode(&certificate.raw_bytes, "the certificate")
    }
}

/// What the log signs, in canonical JSON: sorted keys and no whitespace.
#[derive(serde::Serialize)]
struct SignedEntry<'a> {
    body: &'a str,
    #[serde(rename = "integratedTime")]
    integrated_time: i64,
    #[serde(rename = "logID")]
    log_id: String,
    #[serde(rename = "logIndex")]
    log_index: i64,
}

#[derive(Deserialize)]
struct RecordBody {
    kind: String,
    spec: RecordSpec,
}

#[derive(Deserialize)]
struct RecordSpec {
    data: RecordData,
    signature: RecordSignature,
}

#[derive(Deserialize)]
struct RecordData {
    hash: RecordHash,
}

#[derive(Deserialize)]
struct RecordHash {
    algorithm: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordSignature {
    content: String,
    public_key: RecordKey,
}

#[derive(Deserialize)]
struct RecordKey {
    content: String,
}

impl LogEntry {
    /// The signed entry timestamp must come from a log key of the trust root that was valid at `signed_at`.
    fn verify_timestamp(&self, root: &TrustedRoot, signed_at: i64) -> Result<(), PinError> {
        let promise = self
            .inclusion_promise
            .as_ref()
            .ok_or_else(|| bad("the log entry has no signed timestamp"))?;
        let timestamp = decode(&promise.signed_entry_timestamp, "the log timestamp")?;
        let log_index = self.log_index.get()?;
        for log in &root.tlogs {
            let key = root_bytes(&log.public_key.raw_bytes)?;
            // Logs with another key type cannot have made a P-256 timestamp.
            let Some(point) = key.strip_prefix(P256_SPKI_HEADER) else {
                continue;
            };
            if !log.public_key.valid_for.contains(signed_at)? {
                continue;
            }
            let entry = SignedEntry {
                body: &self.canonicalized_body,
                integrated_time: signed_at,
                log_id: hex(digest(&SHA256, &key).as_ref()),
                log_index,
            };
            let message = serde_json::to_vec(&entry).map_err(|e| bad(e.to_string()))?;
            if UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point)
                .verify(&message, &timestamp)
                .is_ok()
            {
                return Ok(());
            }
        }
        Err(bad(
            "the log entry was not signed by a log of the pinned trust root",
        ))
    }

    /// The logged record must be about this artifact, signature and certificate.
    fn verify_body(&self, artifact: &[u8], signature: &[u8], leaf: &[u8]) -> Result<(), PinError> {
        let body = decode(&self.canonicalized_body, "the log entry")?;
        let record: RecordBody =
            serde_json::from_slice(&body).map_err(|e| bad(format!("the log entry does not parse: {e}")))?;
        if record.kind != "hashedrekord" || record.spec.data.hash.algorithm != "sha256" {
            return Err(bad("the log entry is not a sha256 hashedrekord"));
        }
        if record.spec.data.hash.value != hex(digest(&SHA256, artifact).as_ref()) {
            return Err(bad("the list's content is not the content that was signed"));
        }
        if decode(&record.spec.signature.content, "the logged signature")? != signature {
            return Err(bad("the log entry is about another signature"));
        }
        let pem = decode(
            &record.spec.signature.public_key.content,
            "the logged certificate",
        )?;
        if pem_body(&pem)? != leaf {
            return Err(bad("the log entry is about another certificate"));
        }
        Ok(())
    }
}

fn bad(why: impl Into<String>) -> PinError {
    PinError::Signature(why.into())
}

fn decode(text: &str, what: &str) -> Result<Vec<u8>, PinError> {
    BASE64
        .decode(text)
        .map_err(|e| bad(format!("{what} is not base64: {e}")))
}

fn root_bytes(text: &str) -> Result<Vec<u8>, PinError> {
    BASE64
        .decode(text)
        .map_err(|e| PinError::TrustRoot(format!("a value is not base64: {e}")))
}

/// The DER bytes of a one-certificate PEM text.
fn pem_body(pem: &[u8]) -> Result<Vec<u8>, PinError> {
    let text = std::str::from_utf8(pem).map_err(|_| bad("the logged certificate is not text"))?;
    let base64: String = text
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .flat_map(|line| line.chars().filter(|c| !c.is_whitespace()))
        .collect();
    decode(&base64, "the logged certificate")
}

/// The content of a DER `UTF8String` shorter than 256 bytes.
fn der_utf8(value: &[u8]) -> Option<&[u8]> {
    let (length, content) = match value {
        [0x0c, 0x81, length, content @ ..] => (*length, content),
        [0x0c, length @ 0..=0x7f, content @ ..] => (*length, content),
        _ => return None,
    };
    (content.len() == usize::from(length)).then_some(content)
}

/// Seconds since 1970 of `YYYY-MM-DDTHH:MM:SS[.fraction]Z`; the fraction is dropped.
fn unix_seconds(text: &str) -> Option<i64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let numbers = |text: &str, separator: char| -> Option<[i64; 3]> {
        let mut parts = text.split(separator);
        let mut next = || {
            let part = parts.next()?;
            part.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| part.parse().ok())?
        };
        let values = [next()?, next()?, next()?];
        parts.next().is_none().then_some(values)
    };
    let [year, month, day] = numbers(date, '-')?;
    let [hour, minute, second] = numbers(time.split_once('.').map_or(time, |(whole, _)| whole), ':')?;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let month_index = usize::try_from(month - 1).ok().filter(|index| *index < 12)?;
    let valid = (1970..=9999).contains(&year)
        && (1..=month_days[month_index]).contains(&day)
        && hour < 24
        && minute < 60
        && second <= 60;
    if !valid {
        return None;
    }
    let leaps_before = |year: i64| (year - 1) / 4 - (year - 1) / 100 + (year - 1) / 400;
    let days = (year - 1970) * 365 + leaps_before(year) - leaps_before(1970)
        + month_days[..month_index].iter().sum::<i64>()
        + day
        - 1;
    Some(((days * 24 + hour) * 60 + minute) * 60 + second)
}

#[cfg(test)]
mod time_tests {
    use super::unix_seconds;

    #[test]
    fn utc_times_convert_and_other_text_does_not() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_seconds("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(unix_seconds("2024-02-29T12:34:56.789Z"), Some(1_709_210_096));
        for bad in [
            "",
            "2024-02-30T00:00:00Z",
            "2023-02-29T00:00:00Z",
            "2024-13-01T00:00:00Z",
            "2024-01-01",
            "2024-01-01T00:00:00+01:00",
            "2024-01-01T-1:00:00Z",
        ] {
            assert_eq!(unix_seconds(bad), None, "{bad}");
        }
    }
}
