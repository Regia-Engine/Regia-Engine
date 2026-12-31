// SPDX-License-Identifier: MPL-2.0
//! Tool-free tests of the web package logic: budgets per variant, overrides, header recipes, the
//! wasm reader and manifest refusals. Deterministic inputs only.

use super::*;

fn leb(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
    out.push(id);
    leb(body.len() as u64, out);
    out.extend_from_slice(body);
}

fn name(text: &str, out: &mut Vec<u8>) {
    leb(text.len() as u64, out);
    out.extend_from_slice(text.as_bytes());
}

/// A module with one memory (flags, initial, maximum), the given exports and custom sections.
fn module(flags: u8, initial: u64, maximum: Option<u64>, exports: &[&str], customs: &[&str]) -> Vec<u8> {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    for custom in customs {
        let mut body = Vec::new();
        name(custom, &mut body);
        body.extend_from_slice(b"payload");
        section(0, &body, &mut out);
    }
    let mut imports = Vec::new();
    leb(1, &mut imports);
    name("wbg", &mut imports);
    name("__wbindgen_throw", &mut imports);
    imports.push(0);
    leb(0, &mut imports);
    section(2, &imports, &mut out);
    let mut memory = Vec::new();
    leb(1, &mut memory);
    memory.push(flags);
    leb(initial, &mut memory);
    if let Some(max) = maximum {
        leb(max, &mut memory);
    }
    section(5, &memory, &mut out);
    let mut export = Vec::new();
    leb(exports.len() as u64, &mut export);
    for e in exports {
        name(e, &mut export);
        export.push(0);
        leb(0, &mut export);
    }
    section(7, &export, &mut out);
    out
}

fn file(path: &str, role: FileRole, bytes: u64, brotli: u64) -> FileRecord {
    FileRecord {
        path: path.to_owned(),
        role,
        bytes,
        gzip_bytes: brotli + 10,
        brotli_bytes: Some(brotli),
        blake3: blake3_hex(path.as_bytes()),
    }
}

fn present(name: VariantName, initial: u64, maximum: Option<u64>) -> Variant {
    Variant {
        name,
        state: VariantState::Present {
            wasm: format!("{}/game.wasm", name.dir()),
            glue: format!("{}/game.js", name.dir()),
            initial_memory: initial,
            maximum_memory: maximum,
        },
    }
}

fn find(measures: &[BudgetMeasure], item: BudgetItem, variant: Option<VariantName>) -> &BudgetMeasure {
    measures
        .iter()
        .find(|m| m.item == item && m.variant == variant)
        .unwrap_or_else(|| panic!("no measure {item:?} {variant:?}"))
}

#[test]
fn startup_closure_counts_every_eager_transfer_and_variants_are_measured_separately() {
    use VariantName::{Single, Threaded};
    let files = vec![
        file("index.html", FileRole::Bootstrap, 1_500, 700),
        file("single/game.js", FileRole::Glue(Single), 40_000, 9_000),
        file("single/game.wasm", FileRole::Wasm(Single), 5_000_000, 1_000_000),
        file("threaded/game.js", FileRole::Glue(Threaded), 50_000, 11_000),
        file(
            "threaded/game.wasm",
            FileRole::Wasm(Threaded),
            6_000_000,
            1_300_000,
        ),
        file("packs/start.pak", FileRole::EagerPack, 3_000_000, 2_000_000),
        file("packs/later.pak", FileRole::LazyPack, 9_000_000, 8_000_000),
        file(
            "single/game.wasm.br",
            FileRole::Encoded {
                of: "single/game.wasm".into(),
                encoding: "br".into(),
            },
            1_000_000,
            1_000_000,
        ),
        file("host/_headers", FileRole::Host, 900, 300),
        file("LICENSE.md", FileRole::Notice, 20_000, 6_000),
    ];
    let variants = vec![
        present(Single, 17 * WASM_PAGE, Some(16_384 * WASM_PAGE)),
        present(Threaded, 18 * WASM_PAGE, Some(8_192 * WASM_PAGE)),
    ];
    let limits = budget_limits(&BudgetOverrides::default());
    let measures = measure_budgets(&files, &variants, &limits);
    // Bootstrap once, five items per present variant.
    assert_eq!(measures.len(), 1 + 2 * 5);
    assert_eq!(
        find(&measures, BudgetItem::Bootstrap, None).measured,
        1_500,
        "raw bytes"
    );
    let startup = find(&measures, BudgetItem::StartupWasm, Some(Single));
    assert_eq!(startup.measured, 700 + 9_000 + 1_000_000);
    assert_eq!(
        startup.files,
        ["index.html", "single/game.js", "single/game.wasm"]
    );
    let first = find(&measures, BudgetItem::FirstPlayable, Some(Single));
    assert_eq!(
        first.measured,
        700 + 9_000 + 1_000_000 + 2_000_000,
        "eager pack counted, encodings/host/notices not"
    );
    assert!(
        !first.files.iter().any(|f| f.starts_with("threaded/")),
        "a client fetches one variant"
    );
    let complete = find(&measures, BudgetItem::CompleteContent, Some(Single));
    assert_eq!(complete.measured, first.measured + 8_000_000);
    let threaded = find(&measures, BudgetItem::FirstPlayable, Some(Threaded));
    assert_eq!(threaded.measured, 700 + 11_000 + 1_300_000 + 2_000_000);
    assert_eq!(
        find(&measures, BudgetItem::InitialMemory, Some(Threaded)).measured,
        18 * WASM_PAGE
    );
    assert_eq!(
        find(&measures, BudgetItem::MaximumMemory, Some(Single)).measured,
        1_024 * MIB
    );
    // The single variant's 1 GiB maximum is over the 512 MiB limit; nothing else is.
    let error = check_budgets(&measures).expect_err("1 GiB maximum memory is over the limit");
    assert_eq!(error.code, "web_budget_exceeded");
    assert!(error.detail.contains("maximum_memory (single)"), "{error}");
    assert!(!error.detail.contains("threaded"), "{error}");
}

#[test]
fn absent_variants_are_not_measured_and_an_undeclared_maximum_is_the_wasm32_ceiling() {
    let files = vec![file("index.html", FileRole::Bootstrap, 100, 80)];
    let measures = measure_budgets(
        &files,
        &[present(VariantName::Single, WASM_PAGE, None), threaded_absent()],
        &budget_limits(&BudgetOverrides::default()),
    );
    assert!(measures.iter().all(|m| m.variant != Some(VariantName::Threaded)));
    let max = find(&measures, BudgetItem::MaximumMemory, Some(VariantName::Single));
    assert_eq!(max.measured, 4 * 1_024 * MIB);
    assert!(!max.within_limit);
}

#[test]
fn explicit_overrides_change_limits_visibly_and_bad_ones_are_refused() -> Result<(), WebPackageError> {
    let config = web_config_from_regia_toml(
        "[project]\nname = 'g'\n[web]\nendpoints = ['https://play.example.com', 'wss://relay.example.com:4433']\n[web.budgets]\nfirst_playable_mib = 48\nmaximum_memory_mib = 1024\n",
    )?;
    assert_eq!(config.endpoints.len(), 2);
    let limits = budget_limits(&config.budgets);
    let first = limits
        .iter()
        .find(|l| l.item == BudgetItem::FirstPlayable)
        .ok_or_else(|| WebPackageError::new("test", "missing"))?;
    assert_eq!(first.limit, 48 * MIB);
    assert_eq!(first.source, "Regia.toml [web.budgets] first_playable_mib = 48");
    let bootstrap = limits
        .iter()
        .find(|l| l.item == BudgetItem::Bootstrap)
        .ok_or_else(|| WebPackageError::new("test", "missing"))?;
    assert_eq!((bootstrap.limit, bootstrap.source.as_str()), (8 * KIB, "default"));
    let report = size_report(
        &[],
        &BudgetRecord {
            limits,
            measures: Vec::new(),
        },
    );
    assert!(
        report.contains("Regia.toml [web.budgets] maximum_memory_mib = 1024"),
        "{report}"
    );
    for bad in [
        "[web.budgets]\nbootstrap_kib = 16\n",
        "[web.budgets]\nfirst_playable_mib = 0\n",
        "[web]\nendpoints = ['http://insecure.example.com']\n",
        "[web]\nendpoints = ['https://a.example.com/path']\n",
        "[web]\nendpoints = ['https://a.example.com:0']\n",
        "[web]\nendpoints = ['https://a.example.com', 'https://a.example.com']\n",
        "[web]\nthreads = true\n",
    ] {
        let error = web_config_from_regia_toml(bad).expect_err(bad);
        assert_eq!(error.code, "web_config_invalid", "{bad}");
    }
    assert_eq!(
        web_config_from_regia_toml("[project]\nname = 'g'\n")?,
        WebConfig::default()
    );
    Ok(())
}

#[test]
fn header_recipe_round_trips_and_types_every_shipped_file() -> Result<(), WebPackageError> {
    let rules = header_rules();
    let text = render_headers_file(&rules);
    assert_eq!(parse_headers_file(&text)?, rules);
    let wasm = headers_for(&rules, "/single/game.wasm");
    assert_eq!(
        wasm.get("content-type").map(String::as_str),
        Some("application/wasm")
    );
    assert_eq!(wasm.get("cache-control").map(String::as_str), Some("no-cache"));
    assert!(!wasm.contains_key("content-encoding"));
    let br = headers_for(&rules, "/single/game.wasm.br");
    assert_eq!(
        br.get("content-type").map(String::as_str),
        Some("application/wasm")
    );
    assert_eq!(br.get("content-encoding").map(String::as_str), Some("br"));
    assert_eq!(br.get("vary").map(String::as_str), Some("Accept-Encoding"));
    assert!(headers_for(&rules, "/packs/0a1b.pak")["cache-control"].contains("immutable"));
    let files = vec![
        file("index.html", FileRole::Bootstrap, 1, 1),
        file("single/game.js", FileRole::Glue(VariantName::Single), 1, 1),
        file("single/game.wasm", FileRole::Wasm(VariantName::Single), 1, 1),
        file(
            "single/game.wasm.gz",
            FileRole::Encoded {
                of: "single/game.wasm".into(),
                encoding: "gzip".into(),
            },
            1,
            1,
        ),
        file("regia-web-package.json", FileRole::Host, 1, 1),
    ];
    check_header_rules(&rules, &files)?;
    // A host that serves wasm as octet-stream, or a .br without its encoding, is refused.
    let mut wrong = rules.clone();
    wrong.retain(|r| r.pattern != "/*.wasm.gz");
    wrong.push(HeaderRule::new(
        "/*.wasm",
        &[("Content-Type", "application/octet-stream")],
    ));
    let error = check_header_rules(&wrong, &files).expect_err("wrong recipe");
    assert_eq!(error.code, "web_headers_invalid");
    assert!(
        error.detail.contains("/single/game.wasm: Content-Type"),
        "{error}"
    );
    assert!(error.detail.contains("Content-Encoding must be gzip"), "{error}");
    assert!(parse_headers_file("  Header: before path\n").is_err());
    assert!(parse_headers_file("/x\n  no-colon\n").is_err());
    let nginx = render_nginx(&rules);
    assert!(nginx.contains("application/wasm wasm"), "{nginx}");
    assert!(nginx.contains("location ^~ /packs/"), "{nginx}");
    let gzip_location = nginx
        .split(r"location ~* \.wasm\.gz$ {")
        .nth(1)
        .and_then(|tail| tail.split('}').next())
        .expect("direct gzip location");
    for required in [
        "default_type \"application/wasm\";",
        "add_header Content-Encoding \"gzip\" always;",
        "add_header Vary \"Accept-Encoding\" always;",
        "add_header X-Content-Type-Options \"nosniff\" always;",
        "add_header Cache-Control \"no-cache\" always;",
    ] {
        assert!(
            gzip_location.contains(required),
            "missing {required}: {gzip_location}"
        );
    }
    Ok(())
}

#[test]
fn wasm_reader_finds_sections_memory_and_refuses_damage_without_panicking() -> Result<(), WebPackageError> {
    let bytes = module(
        0x01,
        17,
        Some(16_384),
        &["memory", "start_web"],
        &["name", "producers"],
    );
    let summary = inspect_wasm(&bytes)?;
    assert_eq!(summary.custom_sections, ["name", "producers"]);
    assert_eq!(summary.exports, ["memory", "start_web"]);
    assert_eq!(summary.imports, ["wbg.__wbindgen_throw"]);
    assert_eq!(
        (
            summary.memory_initial_pages,
            summary.memory_maximum_pages,
            summary.memory_shared
        ),
        (Some(17), Some(16_384), false)
    );
    let shared = inspect_wasm(&module(0x03, 17, Some(100), &[], &[]))?;
    assert!(shared.memory_shared);
    for cut in 0..bytes.len() {
        // Every truncation is an error or a shorter valid prefix, never a panic.
        let _ = inspect_wasm(&bytes[..cut]);
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    for _ in 0..2_000 {
        let mut damaged = bytes.clone();
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let at = 8 + (seed as usize) % (damaged.len() - 8);
        damaged[at] = (seed >> 32) as u8;
        let _ = inspect_wasm(&damaged);
    }
    assert_eq!(
        inspect_wasm(b"not wasm").map_err(|e| e.code),
        Err("web_wasm_invalid")
    );
    Ok(())
}

#[test]
fn shipping_resource_check_refuses_symbols_bridges_and_shared_memory() -> Result<(), WebPackageError> {
    let glue = "export function start_web(canvas, backend, frames) {}\n";
    let clean = inspect_wasm(&module(
        0x01,
        17,
        Some(100),
        &["memory", "start_web"],
        &["producers"],
    ))?;
    check_wasm_resources(&clean, glue, true)?;
    let named = inspect_wasm(&module(
        0x01,
        17,
        Some(100),
        &["start_web"],
        &["name", ".debug_info"],
    ))?;
    let error = check_wasm_resources(&named, glue, true).expect_err("symbols");
    assert!(
        error.detail.contains("\"name\"") && error.detail.contains(".debug_info"),
        "{error}"
    );
    check_wasm_resources(&named, glue, false)?;
    let bridged = inspect_wasm(&module(
        0x01,
        17,
        Some(100),
        &["start_web", "regiaAgent_attach"],
        &[],
    ))?;
    assert!(check_wasm_resources(&bridged, glue, true).is_err());
    let bridge_glue = format!("{glue}window.regiaAgent = {{}};\n");
    assert!(check_wasm_resources(&clean, &bridge_glue, true).is_err());
    assert!(check_wasm_resources(&clean, "export function other() {}", false).is_err());
    let missing_entry = inspect_wasm(&module(0x01, 17, Some(100), &["memory"], &[]))?;
    for shipping in [false, true] {
        let error = check_wasm_resources(&missing_entry, glue, shipping)
            .expect_err("wasm entry missing despite matching glue");
        assert!(error.detail.contains("module does not export start_web"));
    }
    let shared = inspect_wasm(&module(0x03, 17, Some(100), &[], &[]))?;
    assert!(check_wasm_resources(&shared, glue, false).is_err());
    Ok(())
}

#[test]
fn bootstrap_is_tiny_escaped_and_code_free() {
    let html = bootstrap_html("Hello <World> & \"friends\"");
    assert!(
        html.len() < 4 * 1024,
        "bootstrap target is 4 KiB, got {}",
        html.len()
    );
    assert!(html.contains("<title>Hello &lt;World&gt; &amp; &quot;friends&quot;</title>"));
    assert!(html.contains("./single/game.js") && html.contains("./single/game.wasm"));
    assert!(!html.contains("threaded"), "no threaded selection until W07");
    assert!(diagnostics_html().len() < 4 * 1024);
}

#[test]
fn manifest_round_trips_newer_versions_are_refused_as_newer_and_tampering_is_found()
-> Result<(), WebPackageError> {
    let files = vec![
        FileRecord {
            path: "index.html".into(),
            role: FileRole::Bootstrap,
            bytes: 3,
            gzip_bytes: 23,
            brotli_bytes: Some(7),
            blake3: blake3_hex(b"abc"),
        },
        FileRecord {
            path: "single/game.wasm".into(),
            role: FileRole::Wasm(VariantName::Single),
            bytes: 4,
            gzip_bytes: 24,
            brotli_bytes: Some(8),
            blake3: blake3_hex(b"wasm"),
        },
    ];
    let manifest = WebPackageManifest {
        schema: WEB_PACKAGE_SCHEMA.into(),
        format_version: WEB_PACKAGE_FORMAT_VERSION,
        build_id: build_id(&files),
        profile: "shipping".into(),
        development: false,
        game: GameEntry {
            package: "game".into(),
            cdylib: "game".into(),
            export: GAME_ENTRY_EXPORT.into(),
        },
        toolchain: Toolchain {
            rustc: "rustc 1.99.0".into(),
            cargo_profile: "web-release".into(),
            rustflags: String::new(),
            wasm_bindgen: "wasm-bindgen 0.2.129".into(),
            optimizer: Optimizer::Applied {
                version: "wasm-opt version 133 (version_133)".into(),
                args: vec!["-Oz".into()],
            },
            brotli: Some("brotli 1.2.1".into()),
        },
        capabilities: vec!["webassembly".into()],
        variants: vec![
            present(VariantName::Single, WASM_PAGE, Some(WASM_PAGE)),
            threaded_absent(),
        ],
        files,
        packs: Vec::new(),
        budgets: BudgetRecord {
            limits: budget_limits(&BudgetOverrides::default()),
            measures: Vec::new(),
        },
        endpoints: Vec::new(),
    };
    let text = manifest_json(&manifest)?;
    assert_eq!(parse_manifest(&text)?, manifest);
    assert_eq!(manifest_version(text.as_bytes()), Ok(Some(1)));
    assert_eq!(manifest_version(b"{\"schema\":\"other\"}"), Ok(None));
    let newer = text.replace("\"format_version\": 1", "\"format_version\": 2");
    assert_eq!(
        parse_manifest(&newer).map_err(|e| e.code),
        Err("web_package_newer")
    );
    let unknown = text.replacen("{", "{\n  \"extra\": 1,", 1);
    assert_eq!(
        parse_manifest(&unknown).map_err(|e| e.code),
        Err("web_manifest_invalid")
    );
    let list = vec![
        "index.html".to_owned(),
        "single/game.wasm".to_owned(),
        MANIFEST_FILE.to_owned(),
    ];
    let good = |p: &str| -> std::io::Result<Vec<u8>> {
        Ok(match p {
            "index.html" => b"abc".to_vec(),
            _ => b"wasm".to_vec(),
        })
    };
    verify_package(&manifest, &list, &good)?;
    let tampered = |p: &str| -> std::io::Result<Vec<u8>> {
        Ok(match p {
            "index.html" => b"abd".to_vec(),
            _ => b"wasm".to_vec(),
        })
    };
    let error = verify_package(&manifest, &list, &tampered).expect_err("tampered");
    assert_eq!(error.code, "web_package_integrity");
    let mut extra = list.clone();
    extra.push("threaded/game.wasm".into());
    let error = verify_package(&manifest, &extra, &good).expect_err("unlisted file");
    assert!(
        error.detail.contains("not listed") && error.detail.contains("absent variant threaded"),
        "{error}"
    );
    Ok(())
}

#[test]
fn schema_fingerprint_names_the_manifest_fields() {
    let fingerprint = web_package_schema_fingerprint();
    for field in [
        "build_id",
        "startup_wasm",
        "brotli_bytes",
        "skipped_development",
        "absent",
    ] {
        assert!(fingerprint.contains(field), "{field} missing from {fingerprint}");
    }
    assert!(web_package_migration_sources().is_empty());
    // The value `cargo xtask check-formats --update` records in docs/formats/format-hashes.ron.
    eprintln!(
        "web-package check-formats hash: {}",
        blake3_hex(fingerprint.as_bytes())
    );
}

#[derive(Debug)]
enum NginxMatch {
    Exact(String),
    PrefixNoRegex(String),
    Prefix(String),
    Regex { case_insensitive: bool, pattern: String },
}

#[derive(Debug)]
struct NginxLocation {
    matcher: NginxMatch,
    directives: Vec<String>,
    children: Vec<NginxLocation>,
}

fn parse_one_nginx_location(lines: &[&str], index: &mut usize) -> NginxLocation {
    let line = lines[*index].trim();
    *index += 1;
    let rest = line
        .strip_prefix("location ")
        .unwrap_or_else(|| panic!("expected location header, got {line:?}"));
    let spec = rest.trim_end_matches('{').trim();
    let matcher = if let Some(exact) = spec.strip_prefix("= ") {
        NginxMatch::Exact(exact.trim().to_owned())
    } else if let Some(prefix) = spec.strip_prefix("^~ ") {
        NginxMatch::PrefixNoRegex(prefix.trim().to_owned())
    } else if let Some(pat) = spec.strip_prefix("~* ") {
        NginxMatch::Regex {
            case_insensitive: true,
            pattern: pat.trim().to_owned(),
        }
    } else if let Some(pat) = spec.strip_prefix("~ ") {
        NginxMatch::Regex {
            case_insensitive: false,
            pattern: pat.trim().to_owned(),
        }
    } else {
        NginxMatch::Prefix(spec.to_owned())
    };
    let mut directives = Vec::new();
    let mut children = Vec::new();
    while *index < lines.len() {
        let inner = lines[*index].trim();
        if inner == "}" {
            *index += 1;
            break;
        }
        if inner.starts_with("location ") {
            children.push(parse_one_nginx_location(lines, index));
        } else {
            *index += 1;
            if !inner.is_empty() && !inner.starts_with('#') {
                directives.push(inner.to_owned());
            }
        }
    }
    NginxLocation {
        matcher,
        directives,
        children,
    }
}

fn parse_nginx_locations(nginx: &str) -> Vec<NginxLocation> {
    let lines: Vec<&str> = nginx.lines().collect();
    let mut index = 0;
    let mut out = Vec::new();
    while index < lines.len() {
        let line = lines[index].trim();
        if line.starts_with("location ") {
            out.push(parse_one_nginx_location(&lines, &mut index));
        } else {
            index += 1;
        }
    }
    out
}

/// Evaluates nginx `ngx_http_core_module` location precedence: exact match first, then longest
/// prefix (`^~` stops sibling regex evaluation while still evaluating nested child locations),
/// then sibling regex locations in declaration order, then the longest non-`^~` prefix fallback.
fn select_nginx_location<'a>(locations: &'a [NginxLocation], path: &str) -> Option<&'a NginxLocation> {
    for loc in locations {
        if let NginxMatch::Exact(exact) = &loc.matcher
            && exact == path
        {
            return Some(loc);
        }
    }
    let mut longest_prefix: Option<(&NginxLocation, usize, bool)> = None;
    for loc in locations {
        let (prefix, no_regex) = match &loc.matcher {
            NginxMatch::PrefixNoRegex(p) => (p.as_str(), true),
            NginxMatch::Prefix(p) => (p.as_str(), false),
            _ => continue,
        };
        if path.starts_with(prefix) && longest_prefix.is_none_or(|(_, len, _)| prefix.len() > len) {
            longest_prefix = Some((loc, prefix.len(), no_regex));
        }
    }
    if let Some((loc, _, true)) = longest_prefix {
        return select_nginx_location(&loc.children, path).or(Some(loc));
    }
    for loc in locations {
        if let NginxMatch::Regex {
            case_insensitive,
            pattern,
        } = &loc.matcher
        {
            let full = if *case_insensitive {
                format!("(?i){pattern}")
            } else {
                pattern.clone()
            };
            let re = regex::Regex::new(&full)
                .unwrap_or_else(|e| panic!("invalid regex emitted by render_nginx ({full}): {e}"));
            if re.is_match(path) {
                return select_nginx_location(&loc.children, path).or(Some(loc));
            }
        }
    }
    longest_prefix.map(|(loc, _, _)| select_nginx_location(&loc.children, path).unwrap_or(loc))
}

/// Direct compressed requests under `/packs/` (such as `/packs/ab.wasm.br`
/// and `/packs/ab.js.gz`) must resolve to an nginx location that preserves `Content-Encoding`, the
/// original MIME type (`default_type`), `Vary`, `nosniff`, and immutable `Cache-Control` (ADR-11666).
#[test]
fn nginx_direct_compressed_packs_keep_encoding_and_mime() {
    let rules = header_rules();
    let nginx = render_nginx(&rules);
    let locations = parse_nginx_locations(&nginx);
    assert!(!locations.is_empty(), "expected nginx locations:\n{nginx}");

    let cases: &[(&str, &[&str], &[&str])] = &[
        (
            "/packs/ab.wasm.br",
            &[
                "default_type \"application/wasm\";",
                "add_header Content-Encoding \"br\" always;",
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"public, max-age=31536000, immutable\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &[],
        ),
        (
            "/packs/ab.js.gz",
            &[
                "default_type \"text/javascript; charset=utf-8\";",
                "add_header Content-Encoding \"gzip\" always;",
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"public, max-age=31536000, immutable\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &[],
        ),
        (
            "/packs/ab.wasm.gz",
            &[
                "default_type \"application/wasm\";",
                "add_header Content-Encoding \"gzip\" always;",
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"public, max-age=31536000, immutable\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &[],
        ),
        (
            "/packs/ab.js.br",
            &[
                "default_type \"text/javascript; charset=utf-8\";",
                "add_header Content-Encoding \"br\" always;",
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"public, max-age=31536000, immutable\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &[],
        ),
        (
            "/packs/ab.wasm",
            &[
                "default_type \"application/wasm\";",
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"public, max-age=31536000, immutable\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &["Content-Encoding"],
        ),
        (
            "/packs/0a1b.pak",
            &[
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"public, max-age=31536000, immutable\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &["Content-Encoding"],
        ),
        (
            "/single/game.wasm.br",
            &[
                "default_type \"application/wasm\";",
                "add_header Content-Encoding \"br\" always;",
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"no-cache\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &[],
        ),
        (
            "/single/game.js.gz",
            &[
                "default_type \"text/javascript; charset=utf-8\";",
                "add_header Content-Encoding \"gzip\" always;",
                "add_header Vary \"Accept-Encoding\" always;",
                "add_header Cache-Control \"no-cache\" always;",
                "add_header X-Content-Type-Options \"nosniff\" always;",
            ],
            &[],
        ),
    ];

    for (path, required, forbidden) in cases {
        let selected = select_nginx_location(&locations, path)
            .unwrap_or_else(|| panic!("no nginx location selected for {path}:\n{nginx}"));
        let body = selected.directives.join("\n");
        for needle in *required {
            assert!(
                body.contains(needle),
                "path {path} selected {:?}, missing {needle}:\n{body}\nfull nginx:\n{nginx}",
                selected.matcher
            );
        }
        for needle in *forbidden {
            assert!(
                !body.contains(needle),
                "path {path} selected {:?}, unexpectedly contained {needle}:\n{body}",
                selected.matcher
            );
        }
    }
}

/// A page pack's chunk is served as it is on disk; every other file by its encoded size.
#[test]
fn chunk_files_transfer_at_their_size_on_disk() {
    let chunk = file(
        "packs/beach-0123456789abcdef.fpak.c00000",
        FileRole::EagerPack,
        1000,
        10,
    );
    assert_eq!(chunk.transfer_bytes(), 1000);
    assert_eq!(
        file("regia-web-scene.json", FileRole::EagerPack, 1000, 10).transfer_bytes(),
        10
    );
    for other in ["packs/a.fpak", "packs/a.c0", "packs/a.c0000x", "host/a.c00000"] {
        assert!(!is_chunk_file(other), "{other}");
    }
}

#[test]
fn page_header_rules_isolate_every_file_and_the_check_finds_a_gap() -> Result<(), WebPackageError> {
    let files = [
        file("index.html", FileRole::Bootstrap, 1, 1),
        file(
            "single/game.wasm.br",
            FileRole::Encoded {
                of: "single/game.wasm".into(),
                encoding: "br".into(),
            },
            1,
            1,
        ),
        file("packs/a-0.fpak.c00000", FileRole::LazyPack, 1, 1),
        file("LICENSE", FileRole::Notice, 1, 1),
    ];
    let rules = page_header_rules();
    check_header_rules(&rules, &files)?;
    check_isolation(&rules, &files)?;
    assert_eq!(parse_headers_file(&render_headers_file(&rules))?, rules);
    assert!(is_isolated(&rules) && !is_isolated(&header_rules()));

    let error = check_isolation(&header_rules(), &files).expect_err("no isolation headers");
    assert_eq!(error.code, "web_headers_invalid");
    for path in ["/index.html", "/packs/a-0.fpak.c00000", "/LICENSE"] {
        assert!(
            error
                .detail
                .contains(&format!("{path}: Cross-Origin-Resource-Policy")),
            "{error}"
        );
    }

    // nginx drops inherited headers in a location that adds its own, so each one repeats them.
    let nginx = render_nginx(&rules);
    let locations = nginx
        .lines()
        .filter(|line| line.trim_start().starts_with("location "))
        .count();
    for (name, value) in ISOLATION_HEADERS {
        assert_eq!(
            nginx
                .matches(&format!("add_header {name} \"{value}\" always;"))
                .count(),
            locations
        );
        assert!(nginx.contains(&format!("\nadd_header {name} {value} always;")));
    }
    Ok(())
}

#[test]
fn isolated_diagnostics_check_the_isolation_headers() {
    let page = isolated_diagnostics_html();
    for want in [
        "'false WRONG (see the rows below)'",
        "['cross-origin-resource-policy', 'same-origin']",
        "'../regia-web-scene.json': 'application/json'",
        "WRONG (want ${n}: ${v})",
        "needs the three Cross-Origin headers",
    ] {
        assert!(page.contains(want), "{want}");
    }
    assert!(!page.contains("matter only for the threaded variant"));
}

/// The scene index, the chunk files and the manifest have to agree.
#[test]
fn scene_check_finds_missing_changed_and_extra_chunks() -> Result<(), WebPackageError> {
    const ROCKS: &str = "cooked/rocks.vgpack";
    let config = PageConfig {
        name: "rocks".into(),
        scene: ROCKS.into(),
        packs: Vec::new(),
        geometry: vec![ROCKS.into()],
        startup: Vec::new(),
    };
    let source = PageSource {
        path: ROCKS.into(),
        stem: "rocks".into(),
        geometry: true,
    };
    let mut bytes = b"VGPK".to_vec();
    bytes.resize(300_000, 7);
    let pack = config.pack(&[(source.clone(), bytes)])?;
    let error = config
        .pack(&[(source, b"junk".to_vec())])
        .expect_err("not a geometry pack");
    assert_eq!(error.code, "web_page_invalid");

    let mut shipped = pack.chunks.clone();
    let index = pack.scene.to_json().expect("encode").into_bytes();
    shipped.insert("regia-web-scene.json".into(), index);
    let records = |shipped: &BTreeMap<String, Vec<u8>>| -> Vec<FileRecord> {
        shipped
            .iter()
            .map(|(path, bytes)| FileRecord {
                blake3: blake3_hex(bytes),
                ..file(path, FileRole::EagerPack, bytes.len() as u64, 1)
            })
            .collect()
    };
    let problems = |shipped: &BTreeMap<String, Vec<u8>>, files: &[FileRecord]| {
        page::scene_problems(files, &[], &|p| {
            shipped
                .get(p)
                .cloned()
                .ok_or_else(|| std::io::ErrorKind::NotFound.into())
        })
    };
    let files = records(&shipped);
    assert_eq!(files.len(), 3, "the index and two chunks");
    assert_eq!(problems(&shipped, &files), Vec::<String>::new());

    let last = pack.chunks.keys().next_back().expect("a chunk").clone();
    let mut missing = shipped.clone();
    missing.remove(&last);
    assert!(problems(&missing, &records(&missing))[0].contains(&last));
    let mut changed = shipped.clone();
    changed.insert(last.clone(), b"other".to_vec());
    assert!(problems(&changed, &records(&changed))[0].contains(&last));
    let mut extra = shipped.clone();
    extra.insert("packs/stale.fpak.c00000".into(), b"old".to_vec());
    assert!(problems(&extra, &records(&extra))[0].contains("packs/stale.fpak.c00000: not named"));

    let wrong = PackRef {
        path: last,
        blake3: blake3_hex(b"other"),
        bytes: 5,
    };
    let found = page::scene_problems(&files, &[wrong], &|p| Ok(shipped[p].clone()));
    assert!(found[0].contains("differs from its file record"), "{found:?}");
    Ok(())
}
