// SPDX-License-Identifier: MPL-2.0
use super::*;

/// The attributes every icon's root element carries in the house style.
const STYLE: [&str; 6] = [
    r#"viewBox="0 0 24 24""#,
    r#"fill="none""#,
    r#"stroke="currentColor""#,
    r#"stroke-width="1.5""#,
    r#"stroke-linecap="round""#,
    r#"stroke-linejoin="round""#,
];

#[test]
fn every_icon_follows_the_house_style() {
    for icon in Icon::ALL {
        let svg = icon.svg();
        let root_end = svg.find('>').unwrap_or(svg.len());
        let root = &svg[..root_end];
        for attr in STYLE {
            assert!(root.contains(attr), "{}: root lacks {attr}", icon.name());
        }
        // No fixed colors, embedded images, text, styles or scripts: the tint is the only color.
        for banned in ["#", "<image", "<text", "style", "<script", "href", "rgb("] {
            assert!(!svg.contains(banned), "{} contains {banned}", icon.name());
        }
    }
}

#[test]
fn names_are_unique_and_match_their_files() {
    let mut names = std::collections::BTreeSet::new();
    for icon in Icon::ALL {
        assert!(names.insert(icon.name()), "duplicate {}", icon.name());
        let file = format!("{}/{}.svg", icon.origin().name(), icon.name());
        assert_eq!(icon.path(), file);
        assert_eq!(Icon::from_name(icon.name()), Some(*icon));
        assert!(
            icon.name().bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
            "{}",
            icon.name()
        );
    }
    assert_eq!(Icon::from_name("no-such-icon"), None);
}

#[test]
fn the_house_set_is_complete_and_the_editor_additions_cover_the_brief() {
    let house = Icon::ALL
        .iter()
        .filter(|i| i.origin() == IconOrigin::House)
        .count();
    assert_eq!(house, 80);
    for name in [
        "mesh",
        "light",
        "camera",
        "audio",
        "physics-body",
        "collider",
        "particle",
        "script",
        "scene",
        "prefab",
        "move",
        "rotate",
        "scale",
        "snap",
        "local",
        "global",
        "play",
        "stop",
        "step",
        "project",
        "import",
        "scan",
        "sort",
        "star",
        "warning-badge",
    ] {
        assert!(Icon::from_name(name).is_some(), "missing {name}");
    }
}

#[test]
fn the_bundled_files_are_all_embedded() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
    let mut on_disk = Vec::new();
    for origin in ["house", "editor"] {
        let entries = match std::fs::read_dir(dir.join(origin)) {
            Ok(entries) => entries,
            Err(err) => panic!("{origin}: {err}"),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".svg") {
                on_disk.push(format!("{origin}/{stem}.svg"));
            }
        }
    }
    on_disk.sort();
    let mut embedded: Vec<String> = Icon::ALL.iter().map(|i| i.path().to_owned()).collect();
    embedded.sort();
    assert_eq!(on_disk, embedded);
}
