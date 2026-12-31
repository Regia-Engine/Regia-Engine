// SPDX-License-Identifier: MPL-2.0
use std::path::{Path, PathBuf};

use super::*;

type Result = anyhow::Result<()>;

struct Tree(PathBuf);
impl Tree {
    fn new() -> Self {
        Self(regia_test_utils::unique_temp_dir("package-hygiene"))
    }
    fn write(&self, path: &str, data: &[u8]) -> Result {
        let path = self.0.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        regia_test_utils::write_atomic(&path, data)?;
        Ok(())
    }
    fn root(&self) -> &Path {
        &self.0
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn planted_host_string_refuses_project_package_by_default() -> Result {
    let project = Tree::new();
    let staging = Tree::new();
    project.write("Regia.toml", b"")?;
    staging.write("player", b"\x7fELF\0owner bench: buildhost\0")?;
    let error = check_project_tree(project.root(), staging.root()).expect_err("host leak rejected");
    assert_eq!(error.code, "package_hygiene_failed");
    let report = error.report.expect("completed report");
    assert!(report.complete);
    assert!(report.findings.iter().any(|hit| hit.rule == "host_string"));
    assert!(!error.location.contains("buildhost"));
    Ok(())
}

#[test]
fn host_string_allowance_is_exact_and_other_strings_still_fail() -> Result {
    let project = Tree::new();
    let staging = Tree::new();
    project.write(
        "Regia.toml",
        b"[package]\nhost_strings_allow = 'host-allow.toml'\n",
    )?;
    project.write(
        "host-allow.toml",
        b"[[allow]]\npath = 'player.exe'\ntext = 'public example /srv/content'\nreason = 'Public documentation example'\n",
    )?;
    staging.write("player.exe", b"MZ\0public example /srv/content\0")?;
    let report = check_project_tree(project.root(), staging.root())?;
    assert_eq!(report.allowed_findings, 1);
    staging.write(
        "player.exe",
        b"MZ\0public example /srv/content\0built on workstation\0",
    )?;
    assert!(check_project_tree(project.root(), staging.root()).is_err());
    staging.write("player.exe", b"MZ\0public example /srv/content-private\0")?;
    assert!(check_project_tree(project.root(), staging.root()).is_err());
    Ok(())
}

#[test]
fn missing_host_string_allow_file_fails_closed() -> Result {
    let project = Tree::new();
    let staging = Tree::new();
    project.write("Regia.toml", b"[package]\nhost_strings_allow = 'missing.toml'\n")?;
    staging.write("player", b"\x7fELF\0clean binary\0")?;
    let error = check_project_tree(project.root(), staging.root()).expect_err("missing allow file");
    assert_eq!(error.code, "package_hygiene_io");
    Ok(())
}

/// Every executable format the stage can hold is scanned; data files are not executables.
#[test]
fn host_string_gate_scans_every_executable_format_and_skips_data_files() -> Result {
    let project = Tree::new();
    let staging = Tree::new();
    project.write("Regia.toml", b"")?;
    staging.write("game", b"\x7fELF\0owner bench, 2026-10-11 arc-sweep\0")?;
    staging.write(
        "libmix.dylib",
        &[b"\xcf\xfa\xed\xfe\0".as_slice(), b"built on workstation\0"].concat(),
    )?;
    staging.write(
        "player.wasm",
        &[b"\0asm\x01\0\0\0".as_slice(), b"buildhost bench\0"].concat(),
    )?;
    staging.write(
        "notes.txt",
        b"built on workstation: a text file with the same words\0",
    )?;
    let error = check_project_tree(project.root(), staging.root()).expect_err("two executables leak");
    assert_eq!(error.code, "package_hygiene_failed");
    let report = error.report.expect("completed report");
    let hosts: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|hit| hit.rule == "host_string")
        .collect();
    assert_eq!(hosts.len(), 2, "{:?}", report.findings);
    assert!(report.complete);
    Ok(())
}

/// The private names unmasked at test time, so this file never spells them out.
fn private_names() -> Vec<String> {
    super::host_strings::PRIVATE
        .iter()
        .map(|(name, _)| name.iter().map(|byte| char::from(byte ^ 0xA5)).collect())
        .collect()
}

/// ADR-10354: the gate's own private names never exist as one printable string in the tool.
#[test]
fn private_names_are_masked_in_the_tool_and_match_case_insensitively() {
    let source = super::host_strings::pattern_source();
    let names = private_names();
    assert_eq!(names.len(), 8);
    for name in &names {
        assert!(source.contains(name.as_str()), "{source}");
    }
    for generic in [
        "/media/",
        "/srv/",
        "/models/",
        "/home/",
        r"192\.168\.",
        r"\.ts\.net",
        "tailscale",
    ] {
        assert!(source.contains(generic), "{source}");
    }
    // No masked byte is printable, so `strings` cannot join two rows into a name.
    assert!(
        super::host_strings::PRIVATE
            .iter()
            .flat_map(|(name, _)| name.iter())
            .all(|byte| !byte.is_ascii_graphic())
    );
    let scanner = super::host_strings::Scanner::new(None).expect("the pattern compiles");
    for text in [
        &b"owner bench: buildhost"[..],
        b"built on workstation today",
        b"built on testhost",
        b"/home/ann/game/src/main.rs",
        b"http://192.168.1.1:5000/desc.xml",
        b"host.station.ts.net",
        b"tailscaled is running",
        b"built by PiercingXX",
    ] {
        assert!(
            scanner.pattern.is_match(text),
            "{:?} must match",
            String::from_utf8_lossy(text)
        );
    }
    // Every private name matches in a sentence and in upper case, without spelling it here.
    for name in &names {
        for text in [
            format!("host {name}.local"),
            format!("built on {}", name.to_uppercase()),
        ] {
            assert!(
                scanner.pattern.is_match(text.as_bytes()),
                "a private name must match"
            );
        }
    }
    // A PE stores the channel labels "left main" and "right main" back to back; `strings` prints
    // `mainright`, which names no host, so the plain compound matches at token boundaries only.
    for clean in [
        &b"owner bench, 2026-10-11 arc-sweep"[..],
        b"/builder/cargo/registry/src/lib.rs",
        b"10.0.0.1:5000",
        b"left mainright maininverse mass",
    ] {
        assert!(
            !scanner.pattern.is_match(clean),
            "{:?}",
            String::from_utf8_lossy(clean)
        );
    }
}

#[test]
fn planted_dev_flag_string_fails_package() -> Result {
    let root = regia_test_utils::unique_temp_dir("package-hygiene-planted-flag");
    regia_test_utils::write_atomic(&root.join("player"), b"\x7fELF\0merged--developer-consoleNEXT")?;
    let policy = Policy {
        forbidden_strings: vec!["--developer-console".into()],
        ..Policy::default()
    };
    let result = check_tree(&root, &policy);
    std::fs::remove_dir_all(root)?;
    assert!(result.is_err(), "a planted dev flag must refuse the package");
    let error = result.expect_err("rejected");
    assert_eq!(error.code, "package_hygiene_failed");
    let report = error.report.expect("completed report");
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].rule, "forbidden_string_1");
    assert_eq!(report.findings[0].offset, 11);
    Ok(())
}

#[test]
fn literals_are_literal_and_case_sensitive_and_regex_is_explicit() -> Result {
    let tree = Tree::new();
    tree.write("player", b"\0aXb DEVELOPMENT FROB_DEBUG7\xff")?;
    let policy = Policy {
        forbidden_strings: vec!["a.b".into(), "development".into()],
        forbidden_patterns: vec![r"FROB_DEBUG[0-9]+".into()],
        ..Policy::default()
    };
    let report = audit_tree(tree.root(), &policy)?;
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].rule, "forbidden_pattern_1");
    Ok(())
}

#[test]
fn deny_term_kinds_names_and_binary_offsets() -> Result {
    let tree = Tree::new();
    tree.write(
        "private-folder/ok.txt",
        "sEcReT secrets secret_key\nReview\n".as_bytes(),
    )?;
    tree.write("binary", b"\xffSECRET\xfe")?;
    let policy = Policy {
        deny_terms: vec![
            "word:secret".into(),
            "sub:private-folder".into(),
            "re:Rev[iI]ew".into(),
        ],
        ..Policy::default()
    };
    let report = audit_tree(tree.root(), &policy)?;
    assert_eq!(report.findings.len(), 5);
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "binary" && f.offset == 1 && f.rule == "deny_term_1")
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.source == "name" && f.rule == "deny_term_2" && f.path == "[redacted]")
    );
    tree.write("private-folder/ok.txt", b"secrets secret_key")?;
    let report = audit_tree(tree.root(), &policy)?;
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.path != "binary" && f.rule == "deny_term_1")
    );
    Ok(())
}

#[test]
fn secrets_in_binary_and_text_are_redacted() -> Result {
    let tree = Tree::new();
    // Synthetic markers assembled here so no real credential or private data is a fixture.
    let samples = [
        (
            "secret_private_key",
            format!("-----BEGIN {} PRIVATE KEY-----", "RSA"),
        ),
        (
            "secret_webhook",
            ["https://discord.com/api/", "webhooks/123456/synthetic"].concat(),
        ),
        (
            "secret_webhook",
            ["https://hooks.slack.com/", "services/TTEST/BTEST/synthetic"].concat(),
        ),
        ("secret_aws_access_key", format!("AKIA{}", "A".repeat(16))),
        ("secret_github_token", format!("ghp_{}", "a".repeat(36))),
        ("secret_github_token", format!("github_pat_{}", "a".repeat(25))),
        ("secret_api_key", format!("sk-{}", "a".repeat(24))),
        ("secret_slack_token", format!("xoxb-{}", "a".repeat(16))),
        (
            "secret_bot_token",
            format!("Bot {}.{}.synthetic", "a".repeat(24), "b".repeat(6)),
        ),
    ];
    for (i, (rule, sample)) in samples.iter().enumerate() {
        tree.write(
            &format!("fixture-{i}"),
            format!("\0prefix {sample} suffix\0").as_bytes(),
        )?;
        let report = audit_tree(tree.root(), &Policy::default())?;
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.path == format!("fixture-{i}") && f.rule == *rule),
            "{rule}"
        );
        let json = serde_json::to_string(&report)?;
        assert!(!json.contains(sample), "report exposed matched bytes");
        let error = check_tree(tree.root(), &Policy::default()).expect_err("secret refused");
        assert!(!error.to_string().contains(sample));
    }
    Ok(())
}

#[test]
fn reviewed_allowance_only_waives_its_path_and_rule() -> Result {
    let tree = Tree::new();
    tree.write("licenses/CREDITS.txt", b"contact@example.invalid\nreserved")?;
    tree.write("settings.txt", b"contact@example.invalid")?;
    let policy = Policy {
        scan_emails: true,
        deny_terms: vec!["reserved".into()],
        allow: vec![Allowance {
            rule: "secret_email".into(),
            path: "licenses/*.txt".into(),
            reason: "Public attribution contact in reviewed licenses".into(),
            definition: None,
        }],
        ..Policy::default()
    };
    let report = audit_tree(tree.root(), &policy)?;
    assert_eq!(report.allowed_findings, 1);
    assert_eq!(report.findings.len(), 2);
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "settings.txt" && f.rule == "secret_email")
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path == "licenses/CREDITS.txt" && f.rule == "deny_term_1")
    );
    Ok(())
}

#[test]
fn glob_semantics_cover_basename_recursive_and_exact_paths() -> Result {
    let tree = Tree::new();
    for path in ["a.txt", "nested/a.txt", "nested/deep/a.txt", "nested/a.bin"] {
        tree.write(path, b"private")?;
    }
    for (glob, allowed) in [
        ("*.txt", 3),
        ("**/*.txt", 3),
        ("nested/*.txt", 1),
        ("nested/**/*.txt", 2),
        ("nested/a.?in", 1),
    ] {
        let policy = Policy {
            deny_terms: vec!["private".into()],
            allow: vec![Allowance {
                rule: "deny_term_1".into(),
                path: glob.into(),
                reason: "Reviewed fixture".into(),
                definition: None,
            }],
            ..Policy::default()
        };
        let report = audit_tree(tree.root(), &policy)?;
        assert_eq!(report.allowed_findings, allowed, "{glob}");
    }
    Ok(())
}

#[test]
fn invalid_policy_fails_without_echoing_patterns() {
    for text in [
        "[package_hygiene]\nforbidden_strings = ['']",
        "[package_hygiene]\nforbidden_patterns = ['sensitive[']",
        "[package_hygiene]\ndeny_terms = ['word:']",
        "[package_hygiene]\ndeny_terms = ['re:(?=sensitive)']",
        "[package_hygiene]\nmax_file_bytes = 0",
        "[package_hygiene]\nscan_secerts = false",
        "[package_hygiene]\nforbidden_strings = 'sensitive'",
        "[package_hygiene]\nforbidden_patterns = ['.*']",
        "[package_hygiene]\nallow = [{rule='secret_email', path='*', reason='reviewed'}]",
        "[package_hygiene]\nallow = [{rule='secret_private_key', path='*', reason=' '}]",
        "[package_hygiene]\nallow = [{rule='secret_private_key', path='../*', reason='reviewed'}]",
        "[package_hygiene]\nallow = [{rule='secret_private_key', path='C:/temp/*', reason='reviewed'}]",
        "[[package_hygiene.rules]]\nid='same'\nkind='string'\nbody='one'\n[[package_hygiene.rules]]\nid='same'\nkind='string'\nbody='two'\n",
        "[[package_hygiene.rules]]\nid='named'\nkind='string'\nbody='kept'\n[[package_hygiene.allow]]\nrule='named'\npath='*'\nreason=' '\n",
    ] {
        let error = Policy::from_manifest(text).expect_err("invalid policy");
        assert_eq!(error.code, "package_hygiene_config");
        assert!(!error.to_string().contains("sensitive"));
    }
}

#[test]
fn manifest_default_and_custom_policy_round_trip() -> Result {
    assert_eq!(
        Policy::from_manifest("[project]\nname='Sample'\n")?,
        Policy::default()
    );
    let policy = Policy::from_manifest(
        "[package_hygiene]\nforbidden_strings=['--developer-console']\nscan_emails=true\nmax_file_bytes=4096\n",
    )?;
    assert_eq!(policy.forbidden_strings, ["--developer-console"]);
    assert!(policy.rules.is_empty());
    assert!(policy.scan_emails);
    assert_eq!(policy.max_file_bytes, 4096);
    let named = Policy::from_manifest(
        "[[package_hygiene.rules]]\nid='dev_console'\nkind='string'\nbody='--developer-console'\n",
    )?;
    assert_eq!(named.rules.len(), 1);
    assert_eq!(named.rules[0].id, "dev_console");
    assert_eq!(named.migrated()?, named);
    Ok(())
}

#[test]
fn ignored_files_are_still_audited_and_order_is_stable() -> Result {
    let tree = Tree::new();
    tree.write(".gitignore", b"ignored/\n")?;
    tree.write("z.bin", b"--developer-console")?;
    tree.write("ignored/a.bin", b"--developer-console")?;
    let policy = Policy {
        forbidden_strings: vec!["--developer-console".into()],
        ..Policy::default()
    };
    let first = audit_tree(tree.root(), &policy)?;
    assert_eq!(first.findings.len(), 2);
    assert_eq!(first.findings[0].path, "ignored/a.bin");
    assert_eq!(first, audit_tree(tree.root(), &policy)?);
    Ok(())
}

#[test]
fn size_entry_and_finding_limits_fail_closed() -> Result {
    let tree = Tree::new();
    tree.write("a", b"private")?;
    tree.write("b", b"private")?;
    let policies = [
        Policy {
            max_file_bytes: 6,
            ..Policy::default()
        },
        Policy {
            max_total_bytes: 7,
            ..Policy::default()
        },
        Policy {
            max_entries: 1,
            ..Policy::default()
        },
        Policy {
            deny_terms: vec!["private".into()],
            max_findings: 1,
            ..Policy::default()
        },
    ];
    for policy in policies {
        assert_eq!(
            audit_tree(tree.root(), &policy)
                .expect_err("incomplete must fail")
                .code,
            "package_hygiene_limit"
        );
    }
    let exact = Policy {
        max_file_bytes: 7,
        max_total_bytes: 14,
        max_entries: 2,
        ..Policy::default()
    };
    assert!(check_tree(tree.root(), &exact).is_ok());
    Ok(())
}

#[test]
fn missing_root_and_corrupt_pak_never_pass() -> Result {
    let tree = Tree::new();
    assert_eq!(
        audit_tree(&tree.root().join("absent"), &Policy::default())
            .expect_err("missing")
            .code,
        "package_hygiene_io"
    );
    tree.write("bad.fpak", b"not a pak")?;
    assert_eq!(
        audit_tree(tree.root(), &Policy::default())
            .expect_err("corrupt")
            .code,
        "package_hygiene_pak"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_never_escape_or_hide_data() -> Result {
    let outside = Tree::new();
    outside.write("private", b"do not open outside")?;
    let tree = Tree::new();
    std::os::unix::fs::symlink(outside.root(), tree.root().join("link"))?;
    assert_eq!(
        audit_tree(tree.root(), &Policy::default())
            .expect_err("link")
            .code,
        "package_hygiene_path"
    );
    std::fs::remove_file(tree.root().join("link"))?;
    std::os::unix::fs::symlink(outside.root().join("absent"), tree.root().join("link"))?;
    assert_eq!(
        audit_tree(tree.root(), &Policy::default())
            .expect_err("dangling link")
            .code,
        "package_hygiene_path"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn non_utf8_and_control_names_are_refused_without_lossy_aliases() -> Result {
    use std::os::unix::ffi::OsStringExt;
    let tree = Tree::new();
    let path = tree.root().join(std::ffi::OsString::from_vec(vec![0xff]));
    match regia_test_utils::write_atomic(&path, b"x") {
        // macOS file systems refuse a name that is not UTF-8 (EILSEQ, 92), so no such file can reach the
        // audit there; the control-character half below still runs (ADR-8784).
        Err(e) if cfg!(target_os = "macos") && e.raw_os_error() == Some(92) => {
            println!("the file system refuses non-UTF-8 names: {e}");
        }
        written => {
            written?;
            assert_eq!(
                audit_tree(tree.root(), &Policy::default())
                    .expect_err("bad name")
                    .code,
                "package_hygiene_path"
            );
            std::fs::remove_file(path)?;
        }
    }
    tree.write("forged\nline", b"x")?;
    let err = audit_tree(tree.root(), &Policy::default()).expect_err("bad name");
    assert!(!err.to_string().contains('\n'));
    Ok(())
}

#[test]
fn compressed_pak_payload_cannot_hide_a_forbidden_string() -> Result {
    use regia_asset::{AssetId, AssetManifest};
    use regia_asset_pipeline::pak_writer::{PakWriteOptions, write_pak};
    use regia_core::id::TypePathHash;

    let cooked = Tree::new();
    let staged = Tree::new();
    let id = AssetId::NIL;
    // Vary the prefix enough to stay below the reader's decompression-bomb ratio cap;
    // the writer deliberately stores extremely repetitive payloads without compression.
    let mut payload = Vec::new();
    for first in b'A'..=b'Z' {
        for second in b'A'..=b'Z' {
            payload.extend_from_slice(&[first, second, b'-']);
        }
    }
    payload.extend_from_slice(&b"--developer-console".repeat(500));
    cooked.write(&regia_asset::cooked_file_name(id), &payload)?;
    write_pak(
        &staged.root().join("base.fpak"),
        cooked.root(),
        &[(id, TypePathHash(0))],
        &AssetManifest::default(),
        &PakWriteOptions::default(),
    )?;
    let policy = Policy {
        forbidden_strings: vec![String::from_utf8(payload.clone())?],
        ..Policy::default()
    };
    let encoded = std::fs::read(staged.root().join("base.fpak"))?;
    let pak = regia_asset::pak::PakReader::from_bytes(encoded.clone(), "fixture", encoded.len() as u64)?;
    let entry = pak.entry(id).expect("fixture entry");
    assert!(entry.compressed_size < entry.size, "fixture must use compression");
    assert!(
        !encoded.windows(payload.len()).any(|w| w == payload),
        "fixture must hide the full literal by compression"
    );
    let report = audit_tree(staged.root(), &policy)?;
    assert_eq!(report.pak_entries_scanned, 1);
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.path.starts_with("base.fpak::") && f.rule == "forbidden_string_1")
    );
    let limited = Policy {
        max_file_bytes: encoded.len() as u64,
        ..policy
    };
    assert_eq!(
        audit_tree(staged.root(), &limited).expect_err("decoded cap").code,
        "package_hygiene_limit"
    );
    Ok(())
}

#[test]
fn untyped_private_key_files_are_rejected_even_with_term_name_scanning_off() -> Result {
    let tree = Tree::new();
    tree.write("keys/dev.key", &[7; 32])?;
    tree.write("keys/id_ed25519.pub", b"public")?;
    let policy = Policy {
        scan_names: false,
        ..Policy::default()
    };
    let report = audit_tree(tree.root(), &policy)?;
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].rule, "secret_key_file");
    assert_eq!(report.findings[0].path, "keys/dev.key");
    Ok(())
}

#[test]
fn optional_secret_and_email_checks_have_explicit_defaults() -> Result {
    let tree = Tree::new();
    tree.write("credits.txt", b"contact@example.invalid")?;
    assert!(check_tree(tree.root(), &Policy::default()).is_ok());
    let email = Policy {
        scan_emails: true,
        ..Policy::default()
    };
    assert_eq!(audit_tree(tree.root(), &email)?.findings[0].rule, "secret_email");
    tree.write("key.txt", b"-----BEGIN PRIVATE KEY-----")?;
    assert!(check_tree(tree.root(), &Policy::default()).is_err());
    assert!(
        check_tree(
            tree.root(),
            &Policy {
                scan_secrets: false,
                ..Policy::default()
            }
        )
        .is_ok()
    );
    Ok(())
}

#[test]
fn policy_size_and_rule_count_caps_are_errors() {
    assert!(Policy::from_manifest(&" ".repeat((1 << 20) + 1)).is_err());
    let policy = Policy {
        forbidden_strings: vec!["x".into(); 1025],
        ..Policy::default()
    };
    assert!(policy.validate().is_err());
    let policy = Policy {
        forbidden_strings: vec!["x".repeat(16_385)],
        ..Policy::default()
    };
    assert!(policy.validate().is_err());
}

#[test]
fn pak_manifest_names_are_data_and_report_the_asset_id() -> Result {
    use regia_asset::{AssetId, AssetManifest, ManifestEntry};
    use regia_asset_pipeline::pak_writer::{PakWriteOptions, write_pak};
    use regia_core::id::TypePathHash;
    let cooked = Tree::new();
    let staged = Tree::new();
    let id = AssetId::NIL;
    cooked.write(&regia_asset::cooked_file_name(id), b"clean payload")?;
    let manifest = AssetManifest {
        entries: vec![ManifestEntry {
            path: "private-assets/missing.txt".into(),
            id,
            type_path: "opaque".into(),
        }],
    };
    write_pak(
        &staged.root().join("base.fpak"),
        cooked.root(),
        &[(id, TypePathHash(0))],
        &manifest,
        &PakWriteOptions::default(),
    )?;
    let policy = Policy {
        deny_terms: vec!["private-assets".into()],
        ..Policy::default()
    };
    let report = audit_tree(staged.root(), &policy)?;
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.source == "name" && f.path == format!("base.fpak::{id}"))
    );
    Ok(())
}

#[test]
fn duplicate_pak_ids_are_an_incomplete_audit_not_a_clean_package() -> Result {
    use regia_asset::{AssetId, AssetManifest};
    use regia_asset_pipeline::pak_writer::{PakWriteOptions, write_pak};
    use regia_core::id::TypePathHash;
    let cooked = Tree::new();
    let staged = Tree::new();
    let id = AssetId::NIL;
    cooked.write(&regia_asset::cooked_file_name(id), b"clean payload")?;
    write_pak(
        &staged.root().join("base.fpak"),
        cooked.root(),
        &[(id, TypePathHash(0)); 2],
        &AssetManifest::default(),
        &PakWriteOptions::default(),
    )?;
    assert_eq!(
        audit_tree(staged.root(), &Policy::default())
            .expect_err("duplicate id")
            .code,
        "package_hygiene_pak"
    );
    Ok(())
}

#[test]
fn public_key_headers_and_bare_service_prefixes_are_not_secrets() -> Result {
    let tree = Tree::new();
    tree.write("public.txt", b"-----BEGIN PUBLIC KEY-----\nghp_short\nsk-short\nhttps://hooks.slack.com/services/\nhttps://discord.com/api/webhooks/\n")?;
    assert!(check_tree(tree.root(), &Policy::default()).is_ok());
    Ok(())
}

#[test]
fn build_path_in_json_scrubbed() -> Result {
    let tree = Tree::new();
    let original = concat!(
        r#"{"mesh":"/home/builder/game/assets/mesh.bin","#,
        r#""srv":"/srv/disk/out/a.gltf","#,
        r#""media":"/media/vol/proj/b.txt","#,
        r#""tmp":"/tmp/work/c.txt","#,
        r#""win":"C:\\Users\\builder\\proj\\d.txt"}"#,
    );
    tree.write("content/scene.json", original.as_bytes())?;
    tree.write("content/scene.ron", br#"("/home/builder/game/x.ron")"#)?;
    tree.write("content/scene.gltf", br#"{"uri":"/srv/disk/models/hero.gltf"}"#)?;
    tree.write("content/note.txt", b"see /media/vol/docs/readme.txt")?;
    tree.write("content/keep.toml", br#"path = "/home/builder/game/x""#)?;
    let report = prepare_stage(tree.root(), &Policy::default(), &StageRules::default())?;
    let json = std::fs::read_to_string(tree.root().join("content/scene.json"))?;
    assert!(!json.contains("/home/"), "{json}");
    assert!(!json.contains("/srv/"), "{json}");
    assert!(!json.contains("/media/"), "{json}");
    assert!(!json.contains("/tmp/"), "{json}");
    assert!(!json.contains("C:\\\\Users"), "{json}");
    assert!(json.contains("game/assets/mesh.bin"), "{json}");
    assert!(json.contains("out/a.gltf"), "{json}");
    assert!(json.contains("proj/b.txt"), "{json}");
    assert!(json.contains("work/c.txt"), "{json}");
    assert!(json.contains("proj/d.txt"), "{json}");
    let ron = std::fs::read_to_string(tree.root().join("content/scene.ron"))?;
    assert!(ron.contains("game/x.ron") && !ron.contains("/home/"), "{ron}");
    let gltf = std::fs::read_to_string(tree.root().join("content/scene.gltf"))?;
    assert!(
        gltf.contains("models/hero.gltf") && !gltf.contains("/srv/"),
        "{gltf}"
    );
    let txt = std::fs::read_to_string(tree.root().join("content/note.txt"))?;
    assert!(
        txt.contains("docs/readme.txt") && !txt.contains("/media/"),
        "{txt}"
    );
    let toml = std::fs::read(tree.root().join("content/keep.toml"))?;
    assert_eq!(toml, br#"path = "/home/builder/game/x""#);
    assert!(report.actions.iter().any(|hit| hit.rule == "build_path"));
    let dumped = serde_json::to_string(&report)?;
    assert!(!dumped.contains("/home/builder"), "{dumped}");
    tree.write("content/scene.json", original.as_bytes())?;
    let reject = Policy {
        path_scrub: PathScrub::Reject,
        ..Policy::default()
    };
    let error = prepare_stage(tree.root(), &reject, &StageRules::default()).expect_err("reject");
    assert_eq!(error.code, "package_hygiene_failed");
    let message = error.to_string();
    let rejected = error.report.expect("report");
    assert!(rejected.findings.iter().any(|hit| hit.rule == "build_path"));
    assert!(!message.contains("/home/builder"), "{message}");
    assert_eq!(
        std::fs::read_to_string(tree.root().join("content/scene.json"))?,
        original
    );
    Ok(())
}

#[test]
fn dev_flag_probe_rejects_a_dev_build() -> Result {
    let tree = Tree::new();
    tree.write("player", b"\x7fELFregia-dev-feature")?;
    let error = prepare_stage(tree.root(), &Policy::default(), &StageRules::default()).expect_err("marker");
    assert_eq!(error.code, "package_hygiene_failed");
    let report = error.report.expect("report");
    assert!(
        report
            .findings
            .iter()
            .any(|hit| hit.rule == "dev_flag" && hit.path == "player")
    );
    assert!(!serde_json::to_string(&report)?.contains("regia-dev-feature"));
    #[cfg(unix)]
    {
        let live = Tree::new();
        write_probe_script(
            &live.root().join("player"),
            "#!/bin/sh\nif [ \"$1\" = \"--regia-dev-probe\" ]; then exit 0; fi\nif [ \"$1\" = \"--regia-cheat-probe\" ]; then exit 0; fi\nexit 2\n",
        )?;
        let error =
            prepare_stage(live.root(), &Policy::default(), &StageRules::default()).expect_err("probe");
        let report = error.report.expect("report");
        assert!(
            report
                .findings
                .iter()
                .any(|hit| hit.rule == "dev_flag" && hit.source == "probe")
        );
        let clean = Tree::new();
        write_probe_script(&clean.root().join("player"), "#!/bin/sh\nexit 2\n")?;
        let report = prepare_stage(clean.root(), &Policy::default(), &StageRules::default())?;
        assert!(report.findings.iter().all(|hit| hit.rule != "dev_flag"));
    }
    Ok(())
}

/// macOS and iOS packages hold Mach-O executables: a dev marker in one is found as in an ELF file,
/// for the thin and universal magics in either byte order, and across the read window's edges.
#[test]
fn a_dev_marker_in_a_mach_o_file_is_found() -> Result {
    for magic in [
        0xfeed_face_u32,
        0xcefa_edfe,
        0xfeed_facf,
        0xcffa_edfe,
        0xcafe_babe,
        0xbeba_feca,
    ] {
        let tree = Tree::new();
        let mut bytes = magic.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"..regia-dev-feature");
        tree.write("player", &bytes)?;
        let error =
            prepare_stage(tree.root(), &Policy::default(), &StageRules::default()).expect_err("marker");
        let report = error.report.expect("report");
        assert!(
            report
                .findings
                .iter()
                .any(|hit| hit.rule == "dev_flag" && hit.offset == 6),
            "{magic:x}: {report:?}"
        );
    }
    for at in [64 * 1024 - 9, 1024 * 1024 - 9, 1024 * 1024, 3 * 1024 * 1024 + 5] {
        let tree = Tree::new();
        let mut bytes = b"\x7fELF".to_vec();
        bytes.resize(at, b'x');
        bytes.extend_from_slice(b"regia-cheat-hook");
        bytes.resize(4 * 1024 * 1024, b'x');
        bytes.extend_from_slice(b"regia-dev-feature");
        tree.write("player", &bytes)?;
        let error =
            prepare_stage(tree.root(), &Policy::default(), &StageRules::default()).expect_err("marker");
        let offsets: Vec<_> = error
            .report
            .expect("report")
            .findings
            .iter()
            .map(|hit| hit.offset)
            .collect();
        assert_eq!(offsets, [at], "the first marker's offset");
    }
    Ok(())
}

/// A stage finding or error names a file as the content audit does: a path the policy forbids is
/// not repeated in the report.
#[test]
fn stage_reports_never_repeat_a_forbidden_name() -> Result {
    const NAME: &str = "synthetic-codename";
    let policy = Policy {
        forbidden_strings: vec![NAME.into()],
        ..Policy::default()
    };
    let hidden = |error: AuditError, what: &str| {
        let text = format!(
            "{error} {error:?} {}",
            serde_json::to_string(&error).expect("json")
        );
        assert!(!text.contains(NAME), "{what}: {text}");
        text
    };
    let tree = Tree::new();
    tree.write(&format!("content/{NAME}.bin"), b"x")?;
    tree.write("content/plain.bin", b"x")?;
    let stage = StageRules {
        stage_allow: Some(vec!["player".into()]),
        ..StageRules::default()
    };
    let error = prepare_stage(tree.root(), &policy, &stage).expect_err("allowlist");
    let text = hidden(error, "a finding");
    assert!(
        text.contains("[redacted]") && text.contains("content/plain.bin"),
        "{text}"
    );

    let small = Policy {
        max_file_bytes: 1,
        ..policy.clone()
    };
    tree.write(&format!("content/{NAME}.bin"), b"xy")?;
    std::fs::remove_file(tree.root().join("content/plain.bin"))?;
    let error = prepare_stage(tree.root(), &small, &StageRules::default()).expect_err("too large");
    assert_eq!(error.code, "package_hygiene_limit");
    hidden(error, "a size limit");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("nowhere", tree.root().join(format!("{NAME}-link")))?;
        std::fs::remove_file(tree.root().join(format!("content/{NAME}.bin")))?;
        let error = prepare_stage(tree.root(), &policy, &StageRules::default()).expect_err("a link");
        assert_eq!(error.code, "package_hygiene_path");
        hidden(error, "a link");
    }
    Ok(())
}

/// A pak is neither text nor code, so preparing the stage reads its first bytes, not all of it.
/// Runs alone in a child process: the peak memory is the process's.
#[cfg(target_os = "linux")]
#[test]
fn preparing_a_stage_does_not_hold_a_large_pak() -> Result {
    const CHILD: &str = "REGIA_TEST_HYGIENE_PAK_STAGE";
    const PAK_BYTES: u64 = 256 * 1024 * 1024;
    let peak_kib = || -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap_or_default()
            .lines()
            .find_map(|line| {
                line.strip_prefix("VmHWM:")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .expect("VmHWM")
    };
    if let Some(root) = std::env::var_os(CHILD) {
        let before = peak_kib();
        prepare_stage(Path::new(&root), &Policy::default(), &StageRules::default())?;
        let grown = peak_kib().saturating_sub(before);
        assert!(
            grown < PAK_BYTES / 1024 / 4,
            "{grown} KiB for a {PAK_BYTES} byte pak"
        );
        std::fs::write(Path::new(&root).join("checked"), b"ok")?;
        return Ok(());
    }
    let tree = Tree::new();
    std::fs::create_dir_all(tree.root().join("content"))?;
    std::fs::File::create(tree.root().join("content/base.fpak"))?.set_len(PAK_BYTES)?;
    let out = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "package_hygiene::tests::preparing_a_stage_does_not_hold_a_large_pak",
            "--nocapture",
        ])
        .env(CHILD, tree.root())
        .output()?;
    assert!(
        out.status.success() && tree.root().join("checked").is_file(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn a_stage_file_outside_the_allowlist_fails() -> Result {
    let tree = Tree::new();
    tree.write("content/a.fpak", b"pak")?;
    tree.write("player", b"ship")?;
    tree.write("secrets.env", b"nope")?;
    let stage = StageRules {
        stage_allow: Some(vec!["content/**".into(), "player".into()]),
        ..StageRules::default()
    };
    let error = prepare_stage(tree.root(), &Policy::default(), &stage).expect_err("allowlist");
    assert_eq!(error.code, "package_hygiene_failed");
    let report = error.report.expect("report");
    assert!(
        report
            .findings
            .iter()
            .any(|hit| hit.rule == "stage_allow" && hit.path == "secrets.env")
    );
    assert!(
        report
            .findings
            .iter()
            .all(|hit| hit.path != "content/a.fpak" && hit.path != "player")
    );
    Ok(())
}

#[test]
fn internal_notes_dropped_legal_notices_kept() -> Result {
    let tree = Tree::new();
    tree.write("content/maps/README.md", b"internal map notes")?;
    tree.write("content/NOTES", b"scratch")?;
    tree.write("content/TODO.txt", b"later")?;
    tree.write("content/design.md", b"# draft")?;
    tree.write("content/legal/NOTICE.md", b"ship this notice")?;
    tree.write("README.md", b"root stays")?;
    let stage = StageRules {
        legal_notices: vec!["content/legal/**".into()],
        ..StageRules::default()
    };
    let report = prepare_stage(tree.root(), &Policy::default(), &stage)?;
    assert!(!tree.root().join("content/maps/README.md").exists());
    assert!(!tree.root().join("content/NOTES").exists());
    assert!(!tree.root().join("content/TODO.txt").exists());
    assert!(!tree.root().join("content/design.md").exists());
    assert_eq!(
        std::fs::read(tree.root().join("content/legal/NOTICE.md"))?,
        b"ship this notice"
    );
    assert_eq!(std::fs::read(tree.root().join("README.md"))?, b"root stays");
    assert!(
        report
            .actions
            .iter()
            .any(|hit| hit.rule == "internal_notes" && hit.path == "content/maps/README.md")
    );
    assert!(
        report
            .actions
            .iter()
            .all(|hit| hit.path != "content/legal/NOTICE.md")
    );
    Ok(())
}

#[test]
fn binary_files_are_never_rewritten() -> Result {
    let tree = Tree::new();
    let bin = b"\0/home/builder/game/secret.bin/srv/disk/a";
    let broken = b"{\"p\":\"/home/builder/game/a.txt\"}\0";
    let glb = b"glTF/home/builder/game/mesh.bin";
    tree.write("content/blob.bin", bin)?;
    tree.write("content/broken.json", broken)?;
    tree.write("content/mesh.glb", glb)?;
    tree.write("content/ok.json", br#"{"p":"/home/builder/game/ok.txt"}"#)?;
    let report = prepare_stage(tree.root(), &Policy::default(), &StageRules::default())?;
    assert_eq!(std::fs::read(tree.root().join("content/blob.bin"))?, bin);
    assert_eq!(std::fs::read(tree.root().join("content/broken.json"))?, broken);
    assert_eq!(std::fs::read(tree.root().join("content/mesh.glb"))?, glb);
    let ok = std::fs::read_to_string(tree.root().join("content/ok.json"))?;
    assert!(ok.contains("game/ok.txt") && !ok.contains("/home/"), "{ok}");
    assert!(report.actions.iter().any(|hit| hit.rule == "build_path"));
    let dumped = serde_json::to_string(&report)?;
    assert!(!dumped.contains("/home/builder"));
    Ok(())
}

#[test]
fn stage_rules_parse_from_the_package_table() -> Result {
    let stage = StageRules::from_manifest(
        "[package]\nstage_allow=['content/**','player']\nlegal_notices=['content/legal/**']\nextra=1\n",
    )?;
    assert_eq!(stage.stage_allow.expect("allow").len(), 2);
    assert_eq!(stage.legal_notices, ["content/legal/**"]);
    let absent = StageRules::from_manifest("[package_hygiene]\nscan_names=false\n")?;
    assert!(absent.stage_allow.is_none());
    assert_eq!(
        StageRules::from_manifest("[package]\nstage_allow=['/abs']\n")
            .expect_err("absolute glob")
            .code,
        "package_hygiene_config"
    );
    Ok(())
}

#[test]
fn audit_reports_a_build_path_without_rewriting() -> Result {
    let project = Tree::new();
    project.write("Regia.toml", b"[project]\nname='Sample'\n")?;
    let stage = project.root().join("stage");
    std::fs::create_dir_all(&stage)?;
    let original = br#"{"p":"/home/builder/game/a.txt"}"#;
    regia_test_utils::write_atomic(&stage.join("a.json"), original)?;
    let error = check_project_tree(project.root(), &stage).expect_err("build path");
    assert_eq!(error.code, "package_hygiene_failed");
    let report = error.report.expect("report");
    assert!(report.findings.iter().any(|hit| hit.rule == "build_path"));
    assert!(report.actions.is_empty());
    assert_eq!(std::fs::read(stage.join("a.json"))?, original);
    Ok(())
}

#[cfg(unix)]
fn write_probe_script(path: &std::path::Path, body: &str) -> Result {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o755)
        .open(path)?;
    file.write_all(body.as_bytes())?;
    Ok(())
}

/// Every agent guide topic ships inside any game binary that links the agent, so no topic may hold
/// a secret-shaped sample: the default shipping audit would refuse the game (for example
/// `secret_api_key` in the `package-hygiene` topic fails the arena sample's `package_e2e`; ADR-8786).
#[test]
fn agent_guide_topics_pass_the_default_secret_scan() -> Result {
    let tree = Tree::new();
    for topic in regia_agent::GUIDE_TOPICS {
        let text = format!("{}\n{}\n", topic.summary, topic.text);
        tree.write(&format!("guide/{}.txt", topic.name), text.as_bytes())?;
    }
    let report = audit_tree(tree.root(), &Policy::default())?;
    let hits: Vec<String> = report
        .findings
        .iter()
        .map(|finding| format!("{} in {}", finding.rule, finding.path))
        .collect();
    assert!(report.complete);
    assert!(hits.is_empty(), "guide topics carry secret-shaped text: {hits:?}");
    Ok(())
}

// ---- v09-ki-tools-package (ADR-11422): KI-TL-021, KI-TL-022, KI-TL-031 ----

/// Deterministic bytes with no secret signature in them (an LCG over a byte set that has no
/// `-`, letters only in lower case, so no signature prefix can form).
fn clean_binary(len: usize) -> Vec<u8> {
    const SET: &[u8] = b"\0\x01\x02\x7f\x80\xfe\xffabcdefghjkmnpqrtuvwyz0123456789";
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(b"\x7fELF");
    let mut state = 0x2545_f491_4f6c_dd1du64;
    while out.len() < len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push(SET[(state >> 33) as usize % SET.len()]);
    }
    out
}

fn new_project_manifest() -> anyhow::Result<String> {
    let template = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../regia_templates/templates/blank/Regia.toml"),
    )?;
    Ok(template
        .replace("{{name}}", "fresh")
        .replace("{{id}}", "com.example.fresh")
        .replace("{{engine_line}}", "0.9"))
}

#[test]
fn ki_tl_031_default_project_packages_a_binary_over_32_mib() -> Result {
    let manifest = new_project_manifest()?;
    assert!(
        !manifest.contains("max_memory_bytes"),
        "a new project leaves the memory ceiling at the default"
    );
    let project = Tree::new();
    project.write("Regia.toml", manifest.as_bytes())?;
    let policy = Policy::from_project(project.root())?;
    assert_eq!(policy.max_memory_bytes, Policy::DEFAULT_MAX_MEMORY_BYTES);
    assert_eq!(policy.max_memory_bytes, 32 << 20);
    assert!(policy.scan_secrets, "secret scanning stays on");

    // 40 MiB shipping binary: over the 32 MiB budget, under the documented bound
    // (`max_file_bytes`, 1 GiB by default).
    let size = 40usize << 20;
    let staging = Tree::new();
    staging.write("player", &clean_binary(size))?;
    let report = check_project_tree(project.root(), staging.root())?;
    assert!(report.complete, "{}", report.incomplete_reason);
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert_eq!(report.bytes_scanned, size as u64);
    assert!(
        report.peak_memory_bytes <= policy.max_memory_bytes,
        "bounded scan: peak {} over the budget",
        report.peak_memory_bytes
    );

    // The bounded scan still sees a signature past 32 MiB, at the offset a whole scan reports.
    let mut planted = clean_binary(size);
    let at = (39usize << 20) + 7;
    let token = format!("sk-{}", "Q".repeat(24));
    planted[at..at + token.len()].copy_from_slice(token.as_bytes());
    let hit = Tree::new();
    hit.write("player", &planted)?;
    let error = check_project_tree(project.root(), hit.root()).expect_err("planted key");
    let report = error.report.expect("report");
    assert!(report.complete);
    let finding = report
        .findings
        .iter()
        .find(|finding| finding.rule == "secret_api_key")
        .expect("secret_api_key finding");
    assert_eq!(finding.offset, at);
    assert_eq!(finding.source, "content");
    assert!(report.peak_memory_bytes <= policy.max_memory_bytes);

    // An old project that set the ceiling keeps it.
    let old = Tree::new();
    old.write("Regia.toml", b"[package_hygiene]\nmax_memory_bytes = 536870912\n")?;
    assert_eq!(Policy::from_project(old.root())?.max_memory_bytes, 536_870_912);
    Ok(())
}

#[test]
fn ki_tl_031_forms_keep_the_signature_start_offsets() -> Result {
    let samples: &[&[u8]] = &[
        b"..-----BEGIN RSA PRIVATE KEY-----..",
        b"x-----BEGIN ENCRYPTED PRIVATE KEY BLOCK-----",
        b"see https://discord.com/api/webhooks/12345/abc def",
        b"HOOKS.SLACK.COM/services/T000/B000/XYZ and more",
        b"key AKIAABCDEFGHIJKLMNOP end",
        b"ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa github_pat_bbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        b"sk-sk-0123456789abcdefghijklmnop",
        b"xoxb-0123456789-more",
        b"Bot aaaaaaaaaaaaaaaaaaaaaaaa.bbbbbb.cccc",
        b"no secret here at all",
    ];
    for (id, original) in super::policy::SECRET_PATTERNS_FOR_TESTS {
        let (_, form) = super::policy::SECRET_FORMS
            .iter()
            .find(|(name, _)| name == id)
            .expect("every signature has a form");
        let whole = regex::bytes::RegexBuilder::new(original).unicode(false).build()?;
        let bounded = regex::bytes::RegexBuilder::new(form.form)
            .unicode(false)
            .case_insensitive(form.insensitive)
            .build()?;
        let doubt = form
            .doubt
            .map(|pattern| {
                regex::bytes::RegexBuilder::new(pattern)
                    .unicode(false)
                    .case_insensitive(form.insensitive)
                    .build()
            })
            .transpose()?;
        for sample in samples {
            if doubt.as_ref().is_some_and(|doubt| doubt.is_match(sample)) {
                continue;
            }
            assert_eq!(
                whole.find(sample).map(|hit| hit.start()),
                bounded.find(sample).map(|hit| hit.start()),
                "{id} on {:?}",
                String::from_utf8_lossy(sample)
            );
        }
    }
    Ok(())
}

#[test]
fn ki_tl_021_not_proven() -> Result {
    let policy = Policy {
        max_memory_bytes: 1 << 16,
        scan_window_bytes: 1 << 14,
        ..Policy::default()
    };
    // A header whose middle word is wider than the bounded form covers: the whole signature
    // matches, the form cannot see it, so the scan must not call the key absent.
    let mut data = clean_binary(200_000);
    let at = 100_000;
    let wide = format!("-----BEGIN {} PRIVATE KEY-----", "A".repeat(70));
    data[at..at + wide.len()].copy_from_slice(wide.as_bytes());
    let tree = Tree::new();
    tree.write("player", &data)?;
    let report = audit_tree(tree.root(), &policy)?;
    assert!(report.complete);
    let finding = report
        .findings
        .iter()
        .find(|finding| finding.rule == "secret_private_key")
        .expect("not proven is reported, not absent");
    assert_eq!(finding.source, super::scan::NOT_PROVEN);
    assert_eq!(finding.offset, at);

    // A header the form covers is an ordinary finding at its exact offset.
    let mut data = clean_binary(200_000);
    let plain = b"-----BEGIN RSA PRIVATE KEY-----";
    data[at..at + plain.len()].copy_from_slice(plain);
    let tree = Tree::new();
    tree.write("player", &data)?;
    let report = audit_tree(tree.root(), &policy)?;
    let finding = report
        .findings
        .iter()
        .find(|finding| finding.rule == "secret_private_key")
        .expect("finding");
    assert_eq!(finding.source, "content");
    assert_eq!(finding.offset, at);

    // Clean input over the budget: complete, nothing reported.
    let tree = Tree::new();
    tree.write("player", &clean_binary(200_000))?;
    let report = audit_tree(tree.root(), &policy)?;
    assert!(
        report.complete && report.findings.is_empty(),
        "{:?}",
        report.findings
    );
    Ok(())
}

#[test]
fn ki_tl_021_reservation_is_computed() -> Result {
    let mut owned: Vec<(&str, bool)> = super::policy::SECRET_PATTERNS_FOR_TESTS
        .iter()
        .map(|(_, pattern)| (*pattern, false))
        .collect();
    for (_, form) in super::policy::SECRET_FORMS {
        owned.push((form.form, form.insensitive));
        if let Some(doubt) = form.doubt {
            owned.push((doubt, form.insensitive));
        }
    }
    owned.push((super::policy::KEY_FILE_PATTERN_FOR_TESTS, true));
    let mut expected = 0u64;
    for (pattern, insensitive) in &owned {
        let bytes = super::policy::owned_reservation(pattern, *insensitive).expect("owned pattern");
        assert_eq!(Some(bytes), super::policy::program_bytes(pattern, *insensitive));
        let build = |limit: u64| {
            regex::bytes::RegexBuilder::new(pattern)
                .unicode(false)
                .case_insensitive(*insensitive)
                .size_limit(limit as usize)
                .dfa_size_limit(2 << 20)
                .build()
                .is_ok()
        };
        assert!(build(bytes), "compiles at its reservation");
        assert!(
            !build(bytes - 1),
            "the reservation is the smallest limit that compiles"
        );
        expected += bytes;
    }
    let tree = Tree::new();
    let report = audit_tree(tree.root(), &Policy::default())?;
    assert_eq!(report.matcher_bytes, expected);
    assert_eq!(report.matchers_compiled as usize, owned.len());
    assert!(report.matcher_bytes <= Policy::default().max_matcher_bytes);
    Ok(())
}

#[test]
fn ki_tl_021_legacy_allowance_is_refused() -> Result {
    let legacy = "[package_hygiene]\nforbidden_strings = ['legacy-term-one', 'legacy-term-two']\n\
                  [[package_hygiene.allow]]\nrule = 'forbidden_string_1'\npath = 'kept.txt'\nreason = 'Reviewed'\n";
    let project = Tree::new();
    project.write("Regia.toml", legacy.as_bytes())?;
    let error = Policy::from_project(project.root()).expect_err("index-bound allowance");
    assert_eq!(error.code, LEGACY_ALLOWANCE_CODE);
    assert_eq!(error.location, "allow_1");
    assert!(
        !error.to_string().contains("legacy-term"),
        "the refusal does not echo rules"
    );
    // The same file still parses for migration, and the migrated shape loads.
    assert!(Policy::from_manifest(legacy).is_ok());
    let explicit = "[[package_hygiene.rules]]\nid = 'forbidden_string_1'\nkind = 'string'\nbody = 'legacy-term-one'\n\
                    [[package_hygiene.allow]]\nrule = 'forbidden_string_1'\npath = 'kept.txt'\nreason = 'Reviewed'\n";
    let moved = Tree::new();
    moved.write("Regia.toml", explicit.as_bytes())?;
    assert!(Policy::from_project(moved.root()).is_ok());
    // A built-in allowance binds by its stable id and is not refused.
    let builtin = Tree::new();
    builtin.write(
        "Regia.toml",
        b"[package_hygiene]\nforbidden_strings = ['x-term']\n[[package_hygiene.allow]]\nrule = 'secret_api_key'\npath = 'kept.txt'\nreason = 'Reviewed'\n",
    )?;
    assert!(Policy::from_project(builtin.root()).is_ok());
    let page = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/package-hygiene.md"),
    )?;
    assert!(page.contains(LEGACY_ALLOWANCE_CODE), "the code is documented");
    assert!(page.contains(super::scan::NOT_PROVEN), "not_proven is documented");
    Ok(())
}

#[test]
fn ki_tl_021_non_positional_allowance_is_config_error_not_legacy_allowance() -> Result {
    // Non-positional rule ids (such as stage rule `build_path`, custom ids, or non-digit
    // suffixes) without a definition digest fail as `package_hygiene_config`, not
    // `package_hygiene_legacy_allowance`, even when a legacy list is present.
    for rule in [
        "build_path",
        "custom_rule",
        "forbidden_string_foo",
        "forbidden_string_",
    ] {
        let project = Tree::new();
        let manifest = format!(
            "[package_hygiene]\nforbidden_strings = ['x']\n\
             [[package_hygiene.allow]]\nrule = '{rule}'\npath = 'kept.txt'\nreason = 'Reviewed'\n"
        );
        project.write("Regia.toml", manifest.as_bytes())?;
        let error = Policy::from_project(project.root())
            .expect_err("non-positional allowance without digest is rejected");
        assert_eq!(
            error.code, "package_hygiene_config",
            "rule `{rule}` must fail as package_hygiene_config, not {LEGACY_ALLOWANCE_CODE}"
        );
        assert_eq!(error.location, "allow_1");
    }

    // All three positional prefixes followed by ASCII digits are refused as legacy allowances.
    for (list_key, rule) in [
        ("forbidden_strings", "forbidden_string_1"),
        ("forbidden_patterns", "forbidden_pattern_1"),
        ("deny_terms", "deny_term_1"),
    ] {
        let project = Tree::new();
        let manifest = format!(
            "[package_hygiene]\n{list_key} = ['x']\n\
             [[package_hygiene.allow]]\nrule = '{rule}'\npath = 'kept.txt'\nreason = 'Reviewed'\n"
        );
        project.write("Regia.toml", manifest.as_bytes())?;
        let error = Policy::from_project(project.root()).expect_err("positional legacy allowance");
        assert_eq!(error.code, LEGACY_ALLOWANCE_CODE, "{rule}");
        assert_eq!(error.location, "allow_1", "{rule}");
    }

    // A stage allowance with a stored digest still loads beside a legacy list.
    let stored = Tree::new();
    let digest = definition_digest("stage", "build_path");
    let manifest = format!(
        "[package_hygiene]\nforbidden_strings = ['x']\n\
         [[package_hygiene.allow]]\nrule = 'build_path'\npath = 'kept.txt'\nreason = 'Reviewed'\n\
         definition = '{digest}'\n"
    );
    stored.write("Regia.toml", manifest.as_bytes())?;
    assert!(Policy::from_project(stored.root()).is_ok());
    Ok(())
}

/// The sorted `(location id, path)` pairs and the findings of one located audit run.
type LocatedRun = (Vec<(String, String)>, Vec<Finding>);

#[test]
fn ki_tl_022_location_ids_survive_a_directory_reorder() -> Result {
    let files = [
        ("b/two.txt", "forbidden-term"),
        ("a/one.txt", "clean"),
        ("c/deep/three.txt", "forbidden-term"),
        ("a/zero.txt", "forbidden-term"),
        ("root.txt", "clean"),
    ];
    let policy = Policy {
        forbidden_strings: vec!["forbidden-term".into()],
        ..Policy::default()
    };
    let ids = |order: &[(&str, &str)]| -> anyhow::Result<LocatedRun> {
        let tree = Tree::new();
        for (path, body) in order {
            tree.write(path, body.as_bytes())?;
        }
        let mut seen = Vec::new();
        let report = audit_tree_with_locations(tree.root(), &policy, &mut |id, path| {
            seen.push((id.to_owned(), path.to_owned()));
        })?;
        seen.sort();
        Ok((seen, report.findings))
    };
    let forward = ids(&files)?;
    let mut reversed = files;
    reversed.reverse();
    let backward = ids(&reversed)?;
    assert_eq!(forward.0, backward.0, "same tree, same ids");
    assert_eq!(forward.1, backward.1, "same findings, same location ids");
    assert_eq!(forward.1.len(), 3);
    Ok(())
}

/// ADR-12065: an unstripped Mach-O keeps the linker's debug map (`N_OSO` stabs naming every object by
/// absolute path, under any builder's home); the gate rejects it whatever the account is called,
/// and accepts the same image once `strip -S` has removed the stabs.
#[test]
fn an_unstripped_macho_debug_map_refuses_the_package() -> Result {
    let project = Tree::new();
    let staging = Tree::new();
    project.write("Regia.toml", b"")?;
    // An account name the private-name list cannot know, under the macOS home root.
    let unstripped = super::debug_map::macho_64(
        &[0x64, 0x66, 0x0f],
        b"\0/Users/anyone/game/target/release/deps/game-1a2b.game.3c4d-cgu.0.rcgu.o\0_main\0",
    );
    staging.write("Game.app/Contents/MacOS/game", &unstripped)?;
    let error = check_project_tree(project.root(), staging.root()).expect_err("debug map rejected");
    assert_eq!(error.code, "package_hygiene_failed");
    let report = error.report.expect("completed report");
    let maps: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|hit| hit.rule == "debug_map")
        .collect();
    assert_eq!(maps.len(), 1, "{:?}", report.findings);
    assert_eq!(maps[0].path, "[executable]");
    assert_eq!(maps[0].offset, 32 + 24 + 16, "the N_OSO entry's file offset");
    // The same check over one built executable (`cargo xtask host-strings`).
    let binary = staging.root().join("Game.app/Contents/MacOS/game");
    let error = check_executable_strings(&binary, None).expect_err("standalone check rejects it");
    assert!(
        error
            .report
            .is_some_and(|report| report.findings.iter().any(|hit| hit.rule == "debug_map"))
    );

    // `strip -S`: the stabs are gone, the global symbol stays.
    staging.write(
        "Game.app/Contents/MacOS/game",
        &super::debug_map::macho_64(&[0x0f], b"\0_main\0"),
    )?;
    check_project_tree(project.root(), staging.root())?;
    check_executable_strings(&binary, None)?;
    Ok(())
}

/// A reviewed host-string exception never waives a debug map: the allow-list matches printable
/// text, and the map is a symbol-table entry.
#[test]
fn a_host_string_allowance_does_not_waive_a_debug_map() -> Result {
    let project = Tree::new();
    let staging = Tree::new();
    // A generic root, so the string gate hits it too and the allowance waives that hit.
    let path = b"/home/anyone/game/target/release/deps/game.o";
    project.write(
        "Regia.toml",
        b"[package]\nhost_strings_allow = 'host-allow.toml'\n",
    )?;
    project.write(
        "host-allow.toml",
        format!(
            "[[allow]]\npath = 'game'\ntext = '{}'\nreason = 'reviewed'\n",
            String::from_utf8_lossy(path)
        )
        .as_bytes(),
    )?;
    let mut names = b"\0".to_vec();
    names.extend_from_slice(path);
    names.push(0);
    staging.write("game", &super::debug_map::macho_64(&[0x66], &names))?;
    let error = check_project_tree(project.root(), staging.root()).expect_err("debug map rejected");
    let report = error.report.expect("completed report");
    assert_eq!(report.allowed_findings, 1, "the reviewed string is waived");
    assert!(
        report.findings.iter().all(|hit| hit.rule == "debug_map"),
        "{:?}",
        report.findings
    );
    assert_eq!(report.findings.len(), 1);
    Ok(())
}

/// The debug map is reported even when the image's host strings fill the finding cap first: on a
/// builder whose home is a gate root, every `N_OSO` path is also a string hit (the v081 Mac run had
/// thousands), and the cap must not hide the rule whose fix is `strip -S` (ADR-12065).
#[test]
fn a_debug_map_survives_a_full_finding_cap() -> Result {
    let project = Tree::new();
    let staging = Tree::new();
    project.write("Regia.toml", b"")?;
    let mut names = b"\0".to_vec();
    for index in 0..200 {
        names.extend_from_slice(format!("/home/anyone/game/target/release/deps/game-{index}.o\0").as_bytes());
    }
    let image = super::debug_map::macho_64(&[0x66], &names);
    staging.write("game", &image)?;

    let binary = staging.root().join("game");
    let error = check_executable_strings(&binary, None).expect_err("the cap is reached");
    assert_eq!(error.code, "package_hygiene_limit");
    let report = error.report.expect("the capped report");
    assert_eq!(report.incomplete_reason, "finding_cap");
    let maps: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|hit| hit.rule == "debug_map")
        .collect();
    assert_eq!(maps.len(), 1, "the capped report keeps the debug map");
    assert_eq!(maps[0].offset, 32 + 24, "the N_OSO entry's file offset");

    let error = check_project_tree(project.root(), staging.root()).expect_err("the staged tree is refused");
    assert!(
        error
            .report
            .is_some_and(|report| report.findings.iter().any(|hit| hit.rule == "debug_map")),
        "the staged-tree audit keeps the debug map under the cap"
    );
    Ok(())
}
