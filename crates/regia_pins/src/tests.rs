// SPDX-License-Identifier: MPL-2.0
//! The list and signature checks against certificate authorities and logs made in the test. No network, and
//! no key or signature is stored.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
    KeyPair, KeyUsagePurpose, PublicKeyData as _, SanType, SigningKey as _, date_time_ymd,
};
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};

use crate::list::hex;
use crate::{ListTrust, PIN_LIST, PinError, PinList, PinnedSigner, Pins, SIGNER};

const IDENTITY: &str = "https://example.com/repository/.workflows/sign.yml@refs/heads/main";
const PROVIDER: &str = "https://issuer.example.com";
/// 2026-06-15T00:00:00Z, inside the certificate validity below.
const SIGNED_AT: i64 = 1_781_481_600;

fn list_for(content: &[u8]) -> String {
    format!(
        "# a comment\n\n{}  sdk/native.lib\n",
        hex(digest(&SHA256, content).as_ref())
    )
}

/// A certificate authority with an intermediate, and a transparency log.
struct Sigstore {
    root_der: Vec<u8>,
    intermediate_der: Vec<u8>,
    intermediate: Issuer<'static, KeyPair>,
    log: KeyPair,
}

fn authority_params(name: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params.not_before = date_time_ymd(2025, 1, 1);
    params.not_after = date_time_ymd(2035, 1, 1);
    params
}

impl Sigstore {
    fn new() -> Self {
        let root_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).expect("root key");
        let root_params = authority_params("test root");
        let root_der = root_params
            .self_signed(&root_key)
            .expect("root certificate")
            .der()
            .to_vec();
        let root = Issuer::new(root_params, root_key);
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).expect("intermediate key");
        let mut params = authority_params("test intermediate");
        // As on the public sigstore intermediate: the verifier wants the purpose on every certificate below the root.
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::CodeSigning];
        let intermediate_der = params
            .signed_by(&key, &root)
            .expect("intermediate certificate")
            .der()
            .to_vec();
        Self {
            root_der,
            intermediate_der,
            intermediate: Issuer::new(params, key),
            log: KeyPair::generate().expect("log key"),
        }
    }

    fn trusted_root(&self) -> Value {
        json!({
            "mediaType": "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
            "tlogs": [{ "publicKey": {
                "rawBytes": BASE64.encode(self.log.subject_public_key_info()),
                "validFor": { "start": "2025-01-01T00:00:00.000Z" },
            }}],
            "certificateAuthorities": [{
                "certChain": { "certificates": [
                    { "rawBytes": BASE64.encode(&self.intermediate_der) },
                    { "rawBytes": BASE64.encode(&self.root_der) },
                ]},
                "validFor": { "start": "2025-01-01T00:00:00Z", "end": "2030-01-01T00:00:00Z" },
            }],
        })
    }

    fn sign(&self, artifact: &[u8]) -> Value {
        self.sign_as(artifact, SIGNED_AT, ExtendedKeyUsagePurpose::CodeSigning)
    }

    fn sign_as(&self, artifact: &[u8], signed_at: i64, purpose: ExtendedKeyUsagePurpose) -> Value {
        let key = KeyPair::generate().expect("signing key");
        let mut params = CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params.not_before = date_time_ymd(2026, 6, 14);
        params.not_after = date_time_ymd(2026, 6, 16);
        params.subject_alt_names = vec![SanType::URI(IDENTITY.try_into().expect("ascii"))];
        params.extended_key_usages = vec![purpose];
        let mut issuer = vec![0x0c, u8::try_from(PROVIDER.len()).expect("short")];
        issuer.extend_from_slice(PROVIDER.as_bytes());
        params.custom_extensions = vec![CustomExtension::from_oid_content(
            &[1, 3, 6, 1, 4, 1, 57264, 1, 8],
            issuer,
        )];
        let leaf = params
            .signed_by(&key, &self.intermediate)
            .expect("signing certificate")
            .der()
            .to_vec();
        let signature = BASE64.encode(key.sign(artifact).expect("signature"));
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            BASE64.encode(&leaf)
        );
        let body = json!({
            "apiVersion": "0.0.1",
            "kind": "hashedrekord",
            "spec": {
                "data": { "hash": { "algorithm": "sha256", "value": hex(digest(&SHA256, artifact).as_ref()) } },
                "signature": { "content": signature, "publicKey": { "content": BASE64.encode(pem) } },
            },
        });
        let body = BASE64.encode(body.to_string());
        let log_id = hex(digest(&SHA256, &self.log.subject_public_key_info()).as_ref());
        let entry =
            format!(r#"{{"body":"{body}","integratedTime":{signed_at},"logID":"{log_id}","logIndex":42}}"#);
        let timestamp = self.log.sign(entry.as_bytes()).expect("log signature");
        json!({
            "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "verificationMaterial": {
                "certificate": { "rawBytes": BASE64.encode(&leaf) },
                "tlogEntries": [{
                    "logIndex": "42",
                    "integratedTime": signed_at.to_string(),
                    "inclusionPromise": { "signedEntryTimestamp": BASE64.encode(timestamp) },
                    "canonicalizedBody": body,
                }],
            },
            "messageSignature": { "signature": signature },
        })
    }
}

fn open(list: &str, root: &Value, bundle: Option<&Value>) -> Result<Pins, PinError> {
    let (root, bundle) = (root.to_string(), bundle.map(Value::to_string));
    Pins::open(
        list,
        Some(&PinnedSigner {
            trusted_root: &root,
            bundle: bundle.as_deref(),
            identity: IDENTITY,
            issuer: PROVIDER,
        }),
    )
}

/// The refusal's text, which must be a signature refusal.
fn refusal(result: Result<Pins, PinError>) -> String {
    match result {
        Err(error @ PinError::Signature(_)) => error.to_string(),
        other => panic!("expected a signature refusal, got {other:?}"),
    }
}

#[test]
fn a_list_signed_under_the_pinned_root_opens_and_checks_files() {
    let sigstore = Sigstore::new();
    let list = list_for(b"native code");
    let pins = open(
        &list,
        &sigstore.trusted_root(),
        Some(&sigstore.sign(list.as_bytes())),
    )
    .expect("opens");
    assert_eq!(pins.trust(), ListTrust::Signed);

    let dir = std::env::temp_dir().join(format!("regia-pins-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("native.lib");
    std::fs::write(&file, b"native code").expect("write");
    pins.list().check_file("sdk/native.lib", &file).expect("matches");

    std::fs::write(&file, b"native c0de").expect("write");
    let tampered = pins.list().check_file("sdk/native.lib", &file);
    let unlisted = pins.list().check_file("sdk/other.lib", &file);
    std::fs::remove_dir_all(&dir).expect("clean up");
    let tampered = tampered.expect_err("a tampered file is refused").to_string();
    for part in [
        "sdk/native.lib",
        &hex(digest(&SHA256, b"native code").as_ref()),
        &hex(digest(&SHA256, b"native c0de").as_ref()),
    ] {
        assert!(tampered.contains(part), "{part} is not in: {tampered}");
    }
    assert!(
        matches!(unlisted, Err(PinError::NotListed { .. })),
        "{unlisted:?}"
    );
}

#[test]
fn a_list_changed_after_signing_is_refused() {
    let sigstore = Sigstore::new();
    let bundle = sigstore.sign(list_for(b"native code").as_bytes());
    let why = refusal(open(
        &list_for(b"other code"),
        &sigstore.trusted_root(),
        Some(&bundle),
    ));
    assert!(why.contains("not the content that was signed"), "{why}");
}

#[test]
fn a_signature_from_another_root_is_refused() {
    let (pinned, other) = (Sigstore::new(), Sigstore::new());
    let list = list_for(b"native code");
    let bundle = other.sign(list.as_bytes());
    let why = refusal(open(&list, &pinned.trusted_root(), Some(&bundle)));
    assert!(
        why.contains("not signed by a log of the pinned trust root"),
        "{why}"
    );

    // The pinned log but another certificate authority.
    let mut root = pinned.trusted_root();
    root["tlogs"] = other.trusted_root()["tlogs"].clone();
    let why = refusal(open(&list, &root, Some(&bundle)));
    assert!(why.contains("does not chain to the pinned trust root"), "{why}");
}

#[test]
fn a_missing_signature_is_refused() {
    let sigstore = Sigstore::new();
    let list = list_for(b"native code");
    let missing = open(&list, &sigstore.trusted_root(), None);
    assert!(matches!(missing, Err(PinError::SignatureMissing)), "{missing:?}");

    let mut bundle = sigstore.sign(list.as_bytes());
    bundle["verificationMaterial"]["tlogEntries"][0]["inclusionPromise"] = Value::Null;
    let why = refusal(open(&list, &sigstore.trusted_root(), Some(&bundle)));
    assert!(why.contains("no signed timestamp"), "{why}");
}

#[test]
fn another_identity_or_issuer_is_refused() {
    let sigstore = Sigstore::new();
    let list = list_for(b"native code");
    let (root, bundle) = (
        sigstore.trusted_root().to_string(),
        sigstore.sign(list.as_bytes()).to_string(),
    );
    let signer = PinnedSigner {
        trusted_root: &root,
        bundle: Some(&bundle),
        identity: IDENTITY,
        issuer: PROVIDER,
    };
    let other_identity = PinnedSigner {
        identity: "https://example.com/another",
        ..signer
    };
    let why = refusal(Pins::open(&list, Some(&other_identity)));
    assert!(why.contains("pinned identity"), "{why}");
    let other_issuer = PinnedSigner {
        issuer: "https://another.example.com",
        ..signer
    };
    let why = refusal(Pins::open(&list, Some(&other_issuer)));
    assert!(why.contains("pinned issuer"), "{why}");
}

#[test]
fn a_certificate_outside_its_time_or_purpose_is_refused() {
    let sigstore = Sigstore::new();
    let list = list_for(b"native code");
    let late = sigstore.sign_as(
        list.as_bytes(),
        SIGNED_AT + 7 * 86_400,
        ExtendedKeyUsagePurpose::CodeSigning,
    );
    let server = sigstore.sign_as(list.as_bytes(), SIGNED_AT, ExtendedKeyUsagePurpose::ServerAuth);
    for bundle in [late, server] {
        let why = refusal(open(&list, &sigstore.trusted_root(), Some(&bundle)));
        assert!(why.contains("does not chain"), "{why}");
    }
}

#[test]
fn a_changed_log_time_or_signature_is_refused() {
    let sigstore = Sigstore::new();
    let list = list_for(b"native code");
    let mut moved = sigstore.sign(list.as_bytes());
    moved["verificationMaterial"]["tlogEntries"][0]["integratedTime"] = json!((SIGNED_AT + 1).to_string());
    let why = refusal(open(&list, &sigstore.trusted_root(), Some(&moved)));
    assert!(why.contains("not signed by a log"), "{why}");

    let mut swapped = sigstore.sign(list.as_bytes());
    swapped["messageSignature"] = sigstore.sign(list.as_bytes())["messageSignature"].clone();
    let why = refusal(open(&list, &sigstore.trusted_root(), Some(&swapped)));
    assert!(why.contains("another signature"), "{why}");
}

#[test]
fn malformed_lists_are_refused_with_the_line() {
    let digest = "a".repeat(64);
    for bad in [
        format!("{digest} one-space"),
        format!("{}  short", &digest[1..]),
        format!("{}  upper", digest.to_uppercase()),
        format!("{digest}  ../outside"),
        format!("{digest}  /absolute"),
        format!("{digest}  "),
    ] {
        let result = PinList::parse(&format!("# list\n{bad}\n"));
        assert!(
            matches!(result, Err(PinError::ListInvalid { line: 2, .. })),
            "{bad}: {result:?}"
        );
    }
    let two = PinList::parse(&format!("{digest}  a\n{}  a\n", "b".repeat(64))).expect("two versions");
    assert!(two.contains("a") && !two.contains("b"));
}

/// The compiled list opens with the compiled signer, so a list edited without a new signature fails here
/// once a signer is pinned.
#[test]
fn the_committed_list_opens_with_the_compiled_signer() {
    let pins = Pins::committed().expect("the committed list opens");
    let expected = if SIGNER.is_some() {
        ListTrust::Signed
    } else {
        ListTrust::Unsigned
    };
    assert_eq!(pins.trust(), expected);
    assert!(pins.list().contains("khronos-gltf/Fox.glb"));
    assert!(
        PIN_LIST
            .lines()
            .filter(|line| !line.starts_with('#'))
            .is_sorted_by_key(|line| &line[66..])
    );
}
