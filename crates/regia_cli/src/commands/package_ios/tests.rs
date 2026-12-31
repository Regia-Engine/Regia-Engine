// SPDX-License-Identifier: MPL-2.0
//! Linux tests of `package_ios` (spec 140 IOS-06, IOS-07, IOS-08 layout, IOS-09 zip writer).

use super::*;

/// A team id and UDIDs that belong to nobody (fixtures only; no real profile is in git).
const TEAM: &str = "ABCDE12345";
const UDID: &str = "00008150-000000000000001C";
const OTHER_UDID: &str = "00008030-0000000000000002";

fn info(target: IosTarget, devices: IosDevices) -> BundleInfo {
    BundleInfo {
        name: "My <Game> & \"Friends\"".into(),
        executable: "my_game".into(),
        identifier: "com.example.mygame".into(),
        short_version: "1.2.3".into(),
        build_number: 7,
        target,
        orientation: IosOrientation::Landscape,
        devices,
        local_network_usage: None,
        microphone_usage: None,
        camera_usage: None,
        handoff_bonjour: false,
        agent_bonjour: true,
    }
}

fn keys(plist: &str) -> BTreeMap<String, PlistValue> {
    parse_plist(plist)
        .expect("parses")
        .as_dict()
        .expect("dict")
        .clone()
}

fn string_list(value: Option<&PlistValue>) -> Vec<String> {
    match value {
        Some(PlistValue::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// A decoded development profile like `security cms -D -i` prints (names and certificates are
/// fake; the shape follows Apple's TN3125).
fn profile_xml(app_id: &str, expires: &str, devices: &[&str]) -> String {
    let devices: String = devices
        .iter()
        .map(|d| format!("\t\t<string>{d}</string>\n"))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
\t<key>AppIDName</key>\n\t<string>XC com example mygame</string>\n\
\t<key>ApplicationIdentifierPrefix</key>\n\t<array>\n\t\t<string>{TEAM}</string>\n\t</array>\n\
\t<key>CreationDate</key>\n\t<date>2026-11-24T20:53:00Z</date>\n\
\t<key>DeveloperCertificates</key>\n\t<array>\n\t\t<data>\n\t\tTUlJ\n\t\tRkFLRQ==\n\t\t</data>\n\t</array>\n\
\t<key>Entitlements</key>\n\t<dict>\n\
\t\t<key>application-identifier</key>\n\t\t<string>{TEAM}.{app_id}</string>\n\
\t\t<key>com.apple.developer.team-identifier</key>\n\t\t<string>{TEAM}</string>\n\
\t\t<key>get-task-allow</key>\n\t\t<true/>\n\
\t\t<key>keychain-access-groups</key>\n\t\t<array>\n\t\t\t<string>{TEAM}.*</string>\n\t\t</array>\n\
\t</dict>\n\
\t<key>ExpirationDate</key>\n\t<date>{expires}</date>\n\
\t<key>Name</key>\n\t<string>iOS Team Provisioning Profile: Some Person &amp; Co</string>\n\
\t<key>Platform</key>\n\t<array>\n\t\t<string>iOS</string>\n\t</array>\n\
\t<key>ProvisionedDevices</key>\n\t<array>\n{devices}\t</array>\n\
\t<key>TeamIdentifier</key>\n\t<array>\n\t\t<string>{TEAM}</string>\n\t</array>\n\
\t<key>TimeToLive</key>\n\t<integer>7</integer>\n\
\t<key>Version</key>\n\t<integer>1</integer>\n\
</dict>\n</plist>\n"
    )
}

/// 2026-11-25T00:00:00Z.
const NOW: i64 = 1_795_564_800;

#[test]
fn plist_dates_and_utc_days_round_trip() {
    assert_eq!(parse_plist_date("1970-01-01T00:00:00Z").expect("epoch"), 0);
    assert_eq!(parse_plist_date("2026-11-25T00:00:00Z").expect("now"), NOW);
    assert_eq!(
        parse_plist_date("2000-03-01T12:30:15Z").expect("leap"),
        951_913_815
    );
    assert_eq!(utc_date(NOW), "2026-11-25");
    assert_eq!(utc_date(951_913_815), "2000-03-01");
    for bad in [
        "2026-11-25",
        "2026-13-01T00:00:00Z",
        "2026-11-25T24:00:00Z",
        "x026-11-25T00:00:00Z",
    ] {
        let error = parse_plist_date(bad).expect_err(bad);
        assert!(
            format!("{error}").contains("ios_profile_invalid"),
            "{bad}: {error}"
        );
    }
}

#[test]
fn info_plist_has_every_spec_140_key_for_the_simulator_and_the_device() {
    for target in [IosTarget::Simulator, IosTarget::Device] {
        let text = info_plist(&info(target, IosDevices::All)).expect("plist");
        let k = keys(&text);
        let s = |key: &str| k.get(key).and_then(PlistValue::as_str).map(str::to_owned);
        assert_eq!(s("CFBundleIdentifier").as_deref(), Some("com.example.mygame"));
        assert_eq!(s("CFBundleExecutable").as_deref(), Some("my_game"));
        assert_eq!(s("CFBundleName").as_deref(), Some("My <Game> & \"Friends\""));
        assert_eq!(
            s("CFBundleDisplayName").as_deref(),
            Some("My <Game> & \"Friends\"")
        );
        assert_eq!(s("CFBundleShortVersionString").as_deref(), Some("1.2.3"));
        assert_eq!(s("CFBundleVersion").as_deref(), Some("7"));
        assert_eq!(s("CFBundlePackageType").as_deref(), Some("APPL"));
        assert_eq!(s("CFBundleInfoDictionaryVersion").as_deref(), Some("6.0"));
        assert_eq!(s("CFBundleDevelopmentRegion").as_deref(), Some("en"));
        assert_eq!(s("MinimumOSVersion").as_deref(), Some("16.0"));
        assert_eq!(
            string_list(k.get("CFBundleSupportedPlatforms")),
            [target.plist_platform()]
        );
        for flag in [
            "LSRequiresIPhoneOS",
            "UIRequiresFullScreen",
            "UIStatusBarHidden",
            "UIApplicationSupportsIndirectInputEvents",
            "CADisableMinimumFrameDurationOnPhone",
        ] {
            assert_eq!(k.get(flag), Some(&PlistValue::Bool(true)), "{flag}");
        }
        assert_eq!(
            k.get("UIViewControllerBasedStatusBarAppearance"),
            Some(&PlistValue::Bool(false))
        );
        assert_eq!(
            k.get("UIDeviceFamily"),
            Some(&PlistValue::Array(vec![
                PlistValue::Integer(1),
                PlistValue::Integer(2)
            ]))
        );
        assert_eq!(
            string_list(k.get("UIRequiredDeviceCapabilities")),
            ["arm64", "metal"]
        );
        // The launch screen is an empty dictionary: no storyboard, and no letterboxing.
        assert_eq!(k.get("UILaunchScreen"), Some(&PlistValue::Dict(BTreeMap::new())));
        assert!(text.contains("<key>UILaunchScreen</key>\n\t<dict/>\n"), "{text}");
        assert_eq!(
            string_list(k.get("UISupportedInterfaceOrientations")),
            [
                "UIInterfaceOrientationLandscapeLeft",
                "UIInterfaceOrientationLandscapeRight"
            ]
        );
        assert!(k.contains_key("UISupportedInterfaceOrientations~ipad"));
        assert!(k.contains_key("CFBundleIcons") && k.contains_key("CFBundleIcons~ipad"));
        // No microphone or local-network key unless enabled.
        for absent in [
            "NSMicrophoneUsageDescription",
            "NSLocalNetworkUsageDescription",
            "NSBonjourServices",
            "NSCameraUsageDescription",
        ] {
            assert!(!k.contains_key(absent), "{absent} present for {target:?}");
        }
        // Every Regia game exports org.regiaengine.bundle (.regiabundle) and opens a copy, not in place.
        assert_eq!(
            k.get("LSSupportsOpeningDocumentsInPlace"),
            Some(&PlistValue::Bool(false))
        );
        let ut_types = match k.get("UTExportedTypeDeclarations") {
            Some(PlistValue::Array(items)) => items,
            other => panic!("UTExportedTypeDeclarations missing: {other:?}"),
        };
        assert_eq!(ut_types.len(), 1);
        let ut_dict = ut_types[0].as_dict().expect("ut dict");
        assert_eq!(
            ut_dict.get("UTTypeIdentifier").and_then(PlistValue::as_str),
            Some(BUNDLE_UTTYPE)
        );
        assert_eq!(string_list(ut_dict.get("UTTypeConformsTo")), ["public.data"]);
        let tag_spec = ut_dict
            .get("UTTypeTagSpecification")
            .and_then(PlistValue::as_dict)
            .expect("tag spec");
        assert_eq!(
            string_list(tag_spec.get("public.filename-extension")),
            [BUNDLE_EXTENSION]
        );
        let doc_types = match k.get("CFBundleDocumentTypes") {
            Some(PlistValue::Array(items)) => items,
            other => panic!("CFBundleDocumentTypes missing: {other:?}"),
        };
        assert_eq!(doc_types.len(), 1);
        let doc_dict = doc_types[0].as_dict().expect("doc dict");
        assert_eq!(
            doc_dict.get("LSHandlerRank").and_then(PlistValue::as_str),
            Some("Owner")
        );
        assert_eq!(string_list(doc_dict.get("LSItemContentTypes")), [BUNDLE_UTTYPE]);
    }
}

#[test]
fn handoff_keys_emit_camera_usage_and_bonjour_service() {
    let mut with_handoff = info(IosTarget::Device, IosDevices::All);
    with_handoff.camera_usage = Some(DEFAULT_CAMERA_USAGE.into());
    with_handoff.local_network_usage = Some(DEFAULT_HANDOFF_LOCAL_NETWORK_USAGE.into());
    with_handoff.handoff_bonjour = true;
    with_handoff.agent_bonjour = false;
    let k = keys(&info_plist(&with_handoff).expect("plist"));
    assert_eq!(
        k.get("NSCameraUsageDescription").and_then(PlistValue::as_str),
        Some(DEFAULT_CAMERA_USAGE)
    );
    assert_eq!(
        k.get("NSLocalNetworkUsageDescription")
            .and_then(PlistValue::as_str),
        Some(DEFAULT_HANDOFF_LOCAL_NETWORK_USAGE)
    );
    assert_eq!(string_list(k.get("NSBonjourServices")), [HANDOFF_BONJOUR_SERVICE]);

    // When both agent and handoff are enabled, both Bonjour service types appear.
    with_handoff.agent_bonjour = true;
    let k_both = keys(&info_plist(&with_handoff).expect("plist"));
    assert_eq!(
        string_list(k_both.get("NSBonjourServices")),
        [BONJOUR_SERVICE, HANDOFF_BONJOUR_SERVICE]
    );
}

#[test]
fn optional_keys_appear_only_when_enabled() {
    let mut with = info(IosTarget::Device, IosDevices::Iphone);
    with.local_network_usage = Some(DEFAULT_LOCAL_NETWORK_USAGE.into());
    with.microphone_usage = Some("Talk to your squad.".into());
    with.orientation = IosOrientation::Portrait;
    let k = keys(&info_plist(&with).expect("plist"));
    assert_eq!(
        k.get("NSLocalNetworkUsageDescription")
            .and_then(PlistValue::as_str),
        Some(DEFAULT_LOCAL_NETWORK_USAGE)
    );
    assert_eq!(string_list(k.get("NSBonjourServices")), [BONJOUR_SERVICE]);
    assert_eq!(
        k.get("NSMicrophoneUsageDescription").and_then(PlistValue::as_str),
        Some("Talk to your squad.")
    );
    // iPhone only: family 1, no iPad keys, portrait upright.
    assert_eq!(
        k.get("UIDeviceFamily"),
        Some(&PlistValue::Array(vec![PlistValue::Integer(1)]))
    );
    assert!(
        !k.contains_key("UISupportedInterfaceOrientations~ipad") && !k.contains_key("CFBundleIcons~ipad")
    );
    assert_eq!(
        string_list(k.get("UISupportedInterfaceOrientations")),
        ["UIInterfaceOrientationPortrait"]
    );
    // iPad only: family 2, the base orientation key still present.
    let k = keys(&info_plist(&info(IosTarget::Device, IosDevices::Ipad)).expect("plist"));
    assert_eq!(
        k.get("UIDeviceFamily"),
        Some(&PlistValue::Array(vec![PlistValue::Integer(2)]))
    );
    assert!(k.contains_key("UISupportedInterfaceOrientations") && !k.contains_key("CFBundleIcons"));
    assert_eq!(orientations(IosOrientation::All, true).len(), 4);
    assert_eq!(orientations(IosOrientation::All, false).len(), 3);
}

#[test]
fn the_plist_writer_escapes_xml_and_refuses_control_characters() {
    let text = info_plist(&info(IosTarget::Simulator, IosDevices::All)).expect("plist");
    assert!(
        text.contains("<string>My &lt;Game&gt; &amp; &quot;Friends&quot;</string>"),
        "{text}"
    );
    assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist"));
    // Same input, same bytes.
    assert_eq!(
        text,
        info_plist(&info(IosTarget::Simulator, IosDevices::All)).expect("again")
    );
    let mut bad = info(IosTarget::Simulator, IosDevices::All);
    bad.name = "Bell\u{7}".into();
    let error = info_plist(&bad).expect_err("control character");
    assert!(format!("{error}").contains("ios_plist_text_invalid"), "{error}");
    // Writer and reader agree on every value kind, entities included.
    let value = PlistValue::Dict(
        [
            ("a".to_owned(), PlistValue::String("x < y & 'z' \t\n".into())),
            ("b".to_owned(), PlistValue::Integer(-42)),
            ("c".to_owned(), PlistValue::Array(vec![])),
            ("d".to_owned(), PlistValue::Date("2026-11-25T00:00:00Z".into())),
            ("e".to_owned(), PlistValue::Data("AAEC".into())),
            ("f".to_owned(), PlistValue::Real("1.5".into())),
            ("g".to_owned(), PlistValue::Bool(false)),
        ]
        .into_iter()
        .collect(),
    );
    assert_eq!(
        parse_plist(&write_plist(&value).expect("write")).expect("read"),
        value
    );
    assert_eq!(
        parse_plist("<plist><string>&#65;&#x42;</string></plist>").expect("refs"),
        PlistValue::String("AB".into())
    );
    for bad in [
        "<plist><dict><string>x</string></dict></plist>",
        "<plist><dict>",
        "<html/>",
    ] {
        assert!(parse_plist(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_profile_parses_without_reading_its_certificates() {
    let p = parse_profile_plist(&profile_xml(
        "com.example.mygame",
        "2026-12-01T20:53:00Z",
        &[UDID],
    ))
    .expect("profile");
    assert_eq!(p.team_id, TEAM);
    assert_eq!(p.app_id, format!("{TEAM}.com.example.mygame"));
    assert_eq!(p.bundle_id, "com.example.mygame");
    assert_eq!(p.devices, [UDID]);
    assert!(p.get_task_allow && !p.all_devices);
    assert_eq!(utc_date(p.expires_unix), "2026-12-01");
    assert_eq!(p.name, "iOS Team Provisioning Profile: Some Person & Co");
    assert!(p.entitlements_xml.contains("<key>get-task-allow</key>"));
    let error = parse_profile_plist("<plist><dict/></plist>").expect_err("empty");
    assert!(format!("{error}").contains("ios_profile_invalid"), "{error}");
}

#[test]
fn profile_checks_refuse_expired_wrong_device_and_wrong_bundle_profiles_with_their_codes() {
    let good = parse_profile_plist(&profile_xml(
        "com.example.mygame",
        "2026-12-01T20:53:00Z",
        &[UDID],
    ))
    .expect("p");
    check_profile(&good, "com.example.mygame", Some(UDID), NOW).expect("valid");
    check_profile(&good, "com.example.mygame", None, NOW).expect("no device to check (Simulator)");
    // UDIDs compare without regard to case.
    check_profile(&good, "com.example.mygame", Some(&UDID.to_lowercase()), NOW).expect("case");
    let code = |result: Result<()>| result.map_or_else(|e| format!("{e}"), |()| "ok".into());
    let wrong_bundle = code(check_profile(&good, "com.example.other", Some(UDID), NOW));
    assert!(
        wrong_bundle.starts_with("ios_profile_bundle_mismatch:"),
        "{wrong_bundle}"
    );
    let expired = parse_profile_plist(&profile_xml(
        "com.example.mygame",
        "2026-11-18T20:53:00Z",
        &[UDID],
    ))
    .expect("p");
    let message = code(check_profile(&expired, "com.example.mygame", Some(UDID), NOW));
    assert!(
        message.starts_with("ios_profile_expired:") && message.contains("2026-11-18"),
        "{message}"
    );
    let missing = code(check_profile(&good, "com.example.mygame", Some(OTHER_UDID), NOW));
    assert!(missing.starts_with("ios_profile_missing_device:"), "{missing}");
    // Every refusal names the maintainer step and never the profile's (personal) name.
    for message in [wrong_bundle, message, missing] {
        assert!(message.contains("Renew it"), "{message}");
        assert!(!message.contains("Some Person"), "{message}");
    }
    // Wildcards: `*` and `prefix.*` cover, a sibling prefix does not.
    assert!(profile_covers_bundle("*", "com.example.mygame"));
    assert!(profile_covers_bundle("com.example.*", "com.example.mygame"));
    assert!(!profile_covers_bundle("com.other.*", "com.example.mygame"));
}

#[test]
fn the_picked_profile_is_valid_exact_and_latest() {
    let parse = |app: &str, expires: &str, devices: &[&str]| {
        parse_profile_plist(&profile_xml(app, expires, devices)).expect("profile")
    };
    let candidates = vec![
        parse("com.example.mygame", "2026-11-20T00:00:00Z", &[UDID]), // expired
        parse("*", "2026-12-30T00:00:00Z", &[UDID]),                  // wildcard, later
        parse("com.example.mygame", "2026-12-01T00:00:00Z", &[UDID]), // exact
        parse("com.example.mygame", "2026-12-02T00:00:00Z", &[OTHER_UDID]), // another device
    ];
    assert_eq!(
        pick_profile(&candidates, "com.example.mygame", Some(UDID), None, NOW),
        Some(2)
    );
    assert_eq!(
        pick_profile(&candidates, "com.example.mygame", Some(OTHER_UDID), None, NOW),
        Some(3)
    );
    assert_eq!(
        pick_profile(
            &candidates,
            "com.example.mygame",
            Some(UDID),
            Some("ZZZZZ99999"),
            NOW
        ),
        None
    );
    assert_eq!(
        pick_profile(&candidates, "org.else.game", Some(UDID), None, NOW),
        Some(1)
    );
    assert_eq!(pick_profile(&[], "com.example.mygame", None, None, NOW), None);
}

#[test]
fn derived_entitlements_make_a_wildcard_app_id_exact() {
    let wildcard = parse_profile_plist(&profile_xml("*", "2026-12-01T00:00:00Z", &[UDID])).expect("profile");
    let derived = derived_entitlements(&wildcard, "com.example.mygame").expect("entitlements");
    let k = keys(&derived);
    assert_eq!(
        k.get("application-identifier").and_then(PlistValue::as_str),
        Some(format!("{TEAM}.com.example.mygame").as_str())
    );
    assert_eq!(
        k.get("com.apple.developer.team-identifier")
            .and_then(PlistValue::as_str),
        Some(TEAM)
    );
    assert_eq!(k.get("get-task-allow"), Some(&PlistValue::Bool(true)));
    // The profile allows `TEAM.*` (TN3125: an allowlist); the app claims its own concrete group.
    // (Before the ios-packaging-review-x fix this asserted the wildcard itself was claimed.)
    assert_eq!(
        string_list(k.get("keychain-access-groups")),
        [format!("{TEAM}.com.example.mygame")]
    );
}

#[test]
fn derived_entitlements_keep_concrete_values_and_drop_uncovered_wildcards() {
    let xml = profile_xml("com.example.mygame", "2026-12-01T00:00:00Z", &[UDID]).replace(
        "\t\t<key>keychain-access-groups</key>\n\t\t<array>\n\t\t\t<string>ABCDE12345.*</string>\n\t\t</array>\n",
        "\t\t<key>aps-environment</key>\n\t\t<string>development</string>\n\
         \t\t<key>com.apple.developer.associated-domains</key>\n\t\t<string>*</string>\n\
         \t\t<key>com.apple.developer.icloud-container-identifiers</key>\n\t\t<array>\n\t\t\t<string>iCloud.*</string>\n\t\t</array>\n\
         \t\t<key>keychain-access-groups</key>\n\t\t<array>\n\t\t\t<string>ABCDE12345.*</string>\n\
         \t\t\t<string>ABCDE12345.com.example.shared</string>\n\t\t\t<string>ABCDE12345.com.example.mygame</string>\n\t\t</array>\n",
    );
    assert!(xml.contains("aps-environment"), "fixture rewrite applied");
    let profile = parse_profile_plist(&xml).expect("profile");
    let k = keys(&derived_entitlements(&profile, "com.example.mygame").expect("entitlements"));
    assert_eq!(
        k.get("aps-environment").and_then(PlistValue::as_str),
        Some("development")
    );
    assert_eq!(
        k.get("com.apple.developer.associated-domains"),
        None,
        "a bare * is never claimed"
    );
    assert_eq!(
        k.get("com.apple.developer.icloud-container-identifiers"),
        None,
        "a wildcard that does not cover the App ID is dropped, and so is the emptied array"
    );
    assert_eq!(
        string_list(k.get("keychain-access-groups")),
        [
            format!("{TEAM}.com.example.mygame"),
            format!("{TEAM}.com.example.shared")
        ],
        "the wildcard becomes the App ID, concrete groups stay, duplicates collapse"
    );
}

#[test]
fn icons_have_every_size_and_no_alpha() {
    let source = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        300,
        200,
        image::Rgba([200, 100, 50, 128]),
    ));
    let icons = icon_pngs(&source, IosDevices::All).expect("icons");
    let names: Vec<&str> = icons.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "AppIcon60x60@2x.png",
            "AppIcon60x60@3x.png",
            "AppIcon76x76@2x~ipad.png",
            "AppIcon83.5x83.5@2x~ipad.png"
        ]
    );
    for ((name, png), (_, size)) in icons.iter().zip(icon_files(IosDevices::All)) {
        let decoded = image::load_from_memory(png).expect("png");
        assert_eq!((decoded.width(), decoded.height()), (size, size), "{name}");
        assert!(!decoded.color().has_alpha(), "{name} carries alpha");
        // Half-transparent orange over black.
        assert_eq!(
            decoded.to_rgb8().get_pixel(size / 2, size / 2).0,
            [100, 50, 25],
            "{name}"
        );
    }
    assert_eq!(icon_pngs(&source, IosDevices::Iphone).expect("iphone").len(), 2);
    let empty = image::DynamicImage::new_rgba8(0, 0);
    assert!(
        format!("{}", icon_pngs(&empty, IosDevices::All).expect_err("empty")).contains("ios_icon_invalid")
    );
}

/// A flat staging directory like `package_ios_app` makes before assembly.
fn staged(root: &Path) -> PathBuf {
    let flat = root.join("my-game");
    std::fs::create_dir_all(flat.join("content")).expect("content");
    std::fs::write(flat.join("my_game"), b"\xcf\xfa\xed\xfe fake mach-o").expect("exe");
    std::fs::write(flat.join("content").join("base.fpak"), vec![7u8; 4096]).expect("pak");
    std::fs::write(flat.join("build_info.json"), b"{\"platform\":\"ios\"}").expect("build info");
    flat
}

fn layout(target: IosTarget) -> (regia_test_utils::TempDir, PathBuf) {
    let dir = regia_test_utils::TempDir::new("package-ios-layout");
    let flat = staged(dir.path());
    let app = dir.path().join("My Game.app");
    let mut bundle = info(target, IosDevices::All);
    bundle.name = "My Game".into();
    let plist = info_plist(&bundle).expect("plist");
    let source = image::DynamicImage::new_rgba8(64, 64);
    let icons = icon_pngs(&source, IosDevices::All).expect("icons");
    let profile = (target == IosTarget::Device).then_some(b"signed-profile-bytes".as_slice());
    assemble_app(&flat, &app, "my_game", &plist, &icons, profile).expect("assemble");
    assert!(!flat.exists(), "the staging moved into the bundle");
    (dir, app)
}

#[test]
fn the_bundle_is_flat_and_matches_spec_140_layout() {
    let (_dir, app) = layout(IosTarget::Device);
    let files = check_app_bundle(&app, IosTarget::Device).expect("valid bundle");
    assert_eq!(
        files,
        [
            "AppIcon60x60@2x.png",
            "AppIcon60x60@3x.png",
            "AppIcon76x76@2x~ipad.png",
            "AppIcon83.5x83.5@2x~ipad.png",
            "Info.plist",
            "PkgInfo",
            "build_info.json",
            "content/base.fpak",
            "embedded.mobileprovision",
            "my_game",
        ]
    );
    // The same bundle is not a Simulator bundle (platform key), and a device bundle needs its profile.
    let wrong = check_app_bundle(&app, IosTarget::Simulator).expect_err("platform");
    assert!(
        format!("{wrong}").contains("CFBundleSupportedPlatforms"),
        "{wrong}"
    );
    std::fs::remove_file(app.join(PROFILE_FILE)).expect("remove");
    let missing = check_app_bundle(&app, IosTarget::Device).expect_err("profile");
    assert!(format!("{missing}").contains(PROFILE_FILE), "{missing}");
    std::fs::remove_file(app.join("AppIcon60x60@3x.png")).expect("remove");
    std::fs::remove_file(app.join("AppIcon60x60@2x.png")).expect("remove");
    let icon = check_app_bundle(&app, IosTarget::Simulator).expect_err("icon");
    assert!(format!("{icon}").contains("ios_bundle_invalid"), "{icon}");
}

#[test]
fn a_simulator_bundle_has_no_profile_and_the_staging_cannot_preempt_bundle_files() {
    let (dir, app) = layout(IosTarget::Simulator);
    let files = check_app_bundle(&app, IosTarget::Simulator).expect("valid");
    assert!(!files.iter().any(|f| f == PROFILE_FILE));
    let flat = staged(&dir.path().join("again"));
    std::fs::write(flat.join("Info.plist"), b"x").expect("plant");
    let error =
        assemble_app(&flat, &dir.path().join("Again.app"), "my_game", "", &[], None).expect_err("reserved");
    assert!(format!("{error}").contains("ios_bundle_invalid"), "{error}");
}

#[test]
fn the_ipa_round_trips_the_bundle_byte_for_byte() {
    let (dir, app) = layout(IosTarget::Device);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(app.join("my_game"), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::fs::set_permissions(app.join("Info.plist"), std::fs::Permissions::from_mode(0o644))
            .expect("chmod");
    }
    let ipa = dir.path().join("My Game.ipa");
    write_ipa(&app, "my_game", &ipa).expect("ipa");
    let bytes = std::fs::read(&ipa).expect("read");
    let entries = read_ipa(&bytes).expect("unzip");
    // Directories first, then files, all under Payload/<Name>.app/.
    assert_eq!(entries[0].path, "Payload/");
    assert_eq!(entries[1].path, "Payload/My Game.app/");
    assert_eq!(entries[2].path, "Payload/My Game.app/content/");
    let files: Vec<&IpaEntry> = entries.iter().filter(|e| !e.path.ends_with('/')).collect();
    let on_disk = check_app_bundle(&app, IosTarget::Device).expect("bundle");
    assert_eq!(files.len(), on_disk.len());
    for entry in &files {
        let rel = entry.path.strip_prefix("Payload/My Game.app/").expect("prefix");
        assert_eq!(entry.data, std::fs::read(app.join(rel)).expect("file"), "{rel}");
    }
    let exe = files.iter().find(|e| e.path.ends_with("/my_game")).expect("exe");
    assert_eq!(exe.mode, 0o755, "the executable keeps its execute bits");
    // The same bundle zips to the same bytes (fixed timestamps, sorted entries).
    assert_eq!(ipa_bytes(&entries).expect("again"), bytes);
    // The apk-size reader (another ZIP reader in this crate) agrees on names and methods.
    let listed = crate::commands::apk_size::read_zip_entries(&bytes).expect("central directory");
    assert_eq!(listed.len(), entries.len());
    assert!(
        listed
            .iter()
            .any(|e| e.name.ends_with("base.fpak") && e.method == 8)
    );
    // Corruption is caught.
    let mut broken = bytes.clone();
    let at = broken.len() / 3;
    broken[at] ^= 0xff;
    assert!(read_ipa(&broken).is_err() || read_ipa(&broken).ok() != Some(entries));
}

#[test]
fn commands_match_spec_140_signing_modes() {
    let app = Path::new("/out/My Game.app");
    assert_eq!(
        sign_command(app, &Signing::AdHoc),
        [
            "codesign",
            "--force",
            "--sign",
            "-",
            "--timestamp=none",
            "/out/My Game.app"
        ]
    );
    let identity = Signing::Identity {
        identity: "0123456789ABCDEF0123456789ABCDEF01234567".into(),
        entitlements: PathBuf::from("/out/entitlements.plist"),
        keychain: Some("build.keychain-db".into()),
    };
    assert_eq!(
        sign_command(app, &identity),
        [
            "codesign",
            "--force",
            "--keychain",
            "build.keychain-db",
            "--sign",
            "0123456789ABCDEF0123456789ABCDEF01234567",
            "--entitlements",
            "/out/entitlements.plist",
            "--generate-entitlement-der",
            "--timestamp=none",
            "/out/My Game.app"
        ]
    );
    assert_eq!(
        verify_command(app),
        [
            "codesign",
            "--verify",
            "--deep",
            "--strict",
            "--verbose=2",
            "/out/My Game.app"
        ]
    );
    assert_eq!(
        plutil_lint_command(Path::new("/a/Info.plist")),
        ["plutil", "-lint", "/a/Info.plist"]
    );
    assert_eq!(
        decode_profile_command(Path::new("/p.mobileprovision")),
        ["security", "cms", "-D", "-i", "/p.mobileprovision"]
    );
    require_macos_host("macos").expect("mac");
    for host in ["linux", "windows"] {
        let error = require_macos_host(host).expect_err(host);
        assert!(format!("{error}").starts_with("ios_needs_macos:"), "{error}");
    }
    assert_eq!(IosTarget::Simulator.triple(), "aarch64-apple-ios-sim");
    assert_eq!(IosTarget::Device.triple(), "aarch64-apple-ios");
}

// Review ios-packaging-review-x: Apple's QA1879 explicitly distinguishes App ID prefix from
// TeamIdentifier. An existing paid team's legacy prefix must survive entitlement derivation.
#[test]
fn review_ios_entitlements_preserve_the_profiles_app_id_prefix() {
    let xml = profile_xml("com.example.mygame", "2026-12-01T00:00:00Z", &[UDID])
        .replace(&format!("{TEAM}."), "OLDPRE1234.")
        // ApplicationIdentifierPrefix is the first standalone TEAM string in this fixture;
        // keep it consistent with the App ID while TeamIdentifier remains the current team.
        .replacen(
            &format!("<string>{TEAM}</string>"),
            "<string>OLDPRE1234</string>",
            1,
        );
    let profile = parse_profile_plist(&xml).expect("legacy-prefix profile");
    check_profile(&profile, "com.example.mygame", Some(UDID), NOW).expect("valid profile");
    let derived = keys(&derived_entitlements(&profile, "com.example.mygame").expect("entitlements"));
    assert_eq!(
        derived.get("application-identifier").and_then(PlistValue::as_str),
        Some("OLDPRE1234.com.example.mygame"),
        "the signature's App ID prefix must match the embedded profile, not its TeamIdentifier"
    );
    assert_eq!(
        derived
            .get("com.apple.developer.team-identifier")
            .and_then(PlistValue::as_str),
        Some(TEAM)
    );
}

// Review ios-packaging-review-x: TN3125's entitlement allowlist is not the app's claims;
// profile wildcards authorize concrete keychain groups, not wildcard signature values.
#[test]
fn review_ios_entitlements_do_not_claim_wildcard_keychain_groups() {
    let profile = parse_profile_plist(&profile_xml(
        "com.example.mygame",
        "2026-12-01T00:00:00Z",
        &[UDID],
    ))
    .expect("development profile with the usual wildcard keychain allowlist");
    let derived = keys(&derived_entitlements(&profile, "com.example.mygame").expect("entitlements"));
    let groups = string_list(derived.get("keychain-access-groups"));
    assert!(
        groups.iter().all(|group| !group.contains('*')),
        "a signature must claim concrete keychain groups (or omit them), got {groups:?}"
    );
}

// Review ios-packaging-review-x: package --json uses this exact failure serializer. The
// documented iOS protocol codes must survive it, as they do for install-ios --json.
#[test]
fn review_ios_package_json_preserves_the_documented_error_code() {
    let error = require_macos_host("linux").expect_err("iOS packaging requires macOS");
    let value = crate::json_out::failure("package_failed", &error);
    assert_eq!(value["ok"], false);
    assert_eq!(
        value["error"]["code"], "ios_needs_macos",
        "agents must be able to branch on the documented code, not parse the message: {value}"
    );
}

/// The package must resolve a configured profile relative to --project, as doctor does.
/// A fresh subprocess isolates cwd and PATH; fake tools stop before any build or signing.
#[cfg(unix)]
#[test]
fn review_ios_relative_profile_is_resolved_from_the_project() {
    use std::os::unix::fs::PermissionsExt as _;
    const CHILD_PROJECT: &str = "REGIA_IOS_REVIEW_PROFILE_CHILD";
    const DECODED: &str = "REGIA_IOS_REVIEW_PROFILE_DECODED";
    const BUILD: &str = "REGIA_IOS_REVIEW_PROFILE_BUILD";
    if let Some(project) = std::env::var_os(CHILD_PROJECT) {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: super::super::PackageArgs,
        }
        let project = PathBuf::from(project);
        let manifest = crate::manifest::Manifest::load(&project).expect("fixture manifest");
        let mut args = <Wrapper as clap::Parser>::try_parse_from([
            "package",
            "--platform",
            "ios",
            "--device",
            "--profile",
            "dev",
            "--format",
            "app",
        ])
        .expect("package args")
        .args;
        args.project = project.clone();
        args.profile = super::super::Profile::Dev;
        let result = super::super::package_ios_app(&project, &manifest, &args);
        let reached = std::env::var_os(BUILD).map(PathBuf::from).expect("build marker");
        assert!(
            reached.is_file(),
            "the valid project-relative profile must be decoded, read and validated before reaching the fake cargo: {result:?}"
        );
        return;
    }

    let root = regia_test_utils::TempDir::new("ios-review-relative-profile");
    let project = root.path().join("project");
    let outside = root.path().join("outside");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(project.join("signing")).expect("signing directory");
    std::fs::create_dir_all(&outside).expect("outside directory");
    std::fs::create_dir_all(&bin).expect("fake tools directory");
    regia_test_utils::write_atomic(
        &project.join("Regia.toml"),
        b"[project]\nname = \"Review\"\nid = \"com.example.mygame\"\nversion = \"1.0.0\"\n\
          [platforms.ios]\nsign_identity = \"fixture-identity\"\nprofile = \"signing/game.mobileprovision\"\n",
    )
    .expect("Regia manifest");
    regia_test_utils::write_atomic(
        &project.join("Cargo.toml"),
        b"[package]\nname = \"review-game\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    )
    .expect("Cargo manifest");
    regia_test_utils::write_atomic(
        &project.join("signing/game.mobileprovision"),
        profile_xml("com.example.mygame", "9999-12-31T00:00:00Z", &[UDID]).as_bytes(),
    )
    .expect("fixture profile");
    for (name, body) in [
        (
            "security",
            "#!/bin/sh\n/bin/cat \"$4\" || exit 1\n: > \"$REGIA_IOS_REVIEW_PROFILE_DECODED\"\n",
        ),
        (
            "cargo",
            "#!/bin/sh\nif [ -f \"$REGIA_IOS_REVIEW_PROFILE_DECODED\" ]; then\n: > \"$REGIA_IOS_REVIEW_PROFILE_BUILD\"\nfi\nexit 1\n",
        ),
    ] {
        let path = bin.join(name);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, body).expect("fake tool");
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("executable");
        std::fs::rename(&tmp, &path).expect("publish fake tool");
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "commands::package::package_ios::tests::review_ios_relative_profile_is_resolved_from_the_project",
            "--nocapture",
        ])
        .current_dir(outside)
        .env(CHILD_PROJECT, &project)
        .env(DECODED, root.path().join("decoded"))
        .env(BUILD, root.path().join("build"))
        .env("PATH", bin)
        .output()
        .expect("isolated test process");
    assert!(
        output.status.success(),
        "packaging from outside --project must find its profile: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `regia package --platform ios --format ipa --json` names the `build_info.json` of the `.app` that
/// was archived, never another bundle's, and null when that bundle is gone.
#[test]
fn kib_ios_package_metadata_the_ipa_result_names_the_bundles_build_info() {
    let (dir, app) = layout(IosTarget::Device);
    std::fs::write(
        dir.path().join("Regia.toml"),
        "[project]\nname = \"My Game\"\nid = \"com.example.my_game\"\nversion = \"0.1.0\"\n",
    )
    .expect("manifest");
    let other = dir.path().join("Another.app");
    std::fs::create_dir_all(&other).expect("another bundle");
    std::fs::write(other.join("build_info.json"), "{\"platform\":\"other\"}").expect("decoy");
    let ipa = dir.path().join("my-game-ios.ipa");
    write_ipa(&app, "my_game", &ipa).expect("ipa");
    let mut args = crate::commands::package::tests::package_args(dir.path());
    args.platform = crate::commands::package::Platform::Ios;
    args.json = true;
    let result = crate::commands::package::json_result(&args, &ipa);
    assert_eq!(result["artifact"], ipa.display().to_string());
    let named = result["build_info"]
        .as_str()
        .unwrap_or_else(|| panic!("the .ipa result names a build_info.json: {result}"));
    assert_eq!(Path::new(named), app.join("build_info.json"));
    // The named file is the one inside the archive.
    let entries = read_ipa(&std::fs::read(&ipa).expect("read")).expect("unzip");
    let archived = entries
        .iter()
        .find(|entry| entry.path == "Payload/My Game.app/build_info.json")
        .expect("archived build info");
    assert_eq!(std::fs::read(named).expect("named file"), archived.data);
    // The `.app` format still names its own file.
    let bundle = crate::commands::package::json_result(&args, &app);
    assert_eq!(
        bundle["build_info"],
        app.join("build_info.json").display().to_string()
    );
    // Refusals: a dry run (its artifact is the output directory), another platform's file with the
    // same extension, and a bundle that is no longer there.
    assert!(crate::commands::package::json_result(&args, dir.path())["build_info"].is_null());
    args.platform = crate::commands::package::Platform::Linux;
    assert!(crate::commands::package::json_result(&args, &ipa)["build_info"].is_null());
    args.platform = crate::commands::package::Platform::Ios;
    std::fs::remove_dir_all(&app).expect("remove the bundle");
    let gone = crate::commands::package::json_result(&args, &ipa);
    assert!(
        gone["build_info"].is_null(),
        "another bundle is never named: {gone}"
    );
}

/// The scene life cycle replaces the SDK stamp: a package that UIKit accepts on SDK 27 declares its
/// scene delegate, and the class name is the one the vendored winit registers.
#[test]
fn kib_ios_lifecycle_platform_plist_declares_the_scene_delegate() {
    for target in [IosTarget::Simulator, IosTarget::Device] {
        for devices in [IosDevices::All, IosDevices::Iphone, IosDevices::Ipad] {
            let k = keys(&info_plist(&info(target, devices)).expect("plist"));
            let manifest = k
                .get("UIApplicationSceneManifest")
                .and_then(PlistValue::as_dict)
                .expect("a scene manifest");
            assert_eq!(
                manifest.get("UIApplicationSupportsMultipleScenes"),
                Some(&PlistValue::Bool(false))
            );
            let Some(PlistValue::Array(scenes)) = manifest
                .get("UISceneConfigurations")
                .and_then(PlistValue::as_dict)
                .and_then(|c| c.get("UIWindowSceneSessionRoleApplication"))
            else {
                panic!("no application scene configuration");
            };
            assert_eq!(scenes.len(), 1);
            let class = scenes[0]
                .as_dict()
                .and_then(|scene| scene.get("UISceneDelegateClassName"))
                .and_then(PlistValue::as_str)
                .expect("a delegate class");
            let winit = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../vendor/winit/src/platform_impl/ios/scene.rs");
            let winit = std::fs::read_to_string(&winit).unwrap_or_default();
            assert!(
                winit.contains(&format!("const NAME: &'static str = \"{class}\";")),
                "the vendored winit registers no class named {class}"
            );
        }
    }
}

/// No packaging path rewrites the linked SDK version of an executable.
#[test]
fn kib_ios_lifecycle_platform_packages_keep_the_linked_sdk() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for file in [
        "src/commands/package_ios.rs",
        "src/commands/package.rs",
        "../../xtask/src/ios_sim_pass.rs",
    ] {
        let source = std::fs::read_to_string(root.join(file)).expect("source");
        assert!(
            !source.contains("set-build-version"),
            "{file} rewrites the build-version load command"
        );
    }
}
