// SPDX-License-Identifier: MPL-2.0
//! Renamed input actions keep a player's saved rebinding (`InputConfig::action_aliases`), and an
//! override naming an action the config neither declares nor aliases logs one warning.
//! Deterministic; temp directories carry the process id and an atomic counter.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_input::{InputOverrides, OVERRIDES_PATH};
use regia_platform::{DirMount, MountPoint, Vfs, VfsPath};

fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("regia-input-alias-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut bytes) = self.0.lock() {
            bytes.extend_from_slice(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `f` with warn-and-above output captured on this thread.
fn capture<T>(f: impl FnOnce() -> T) -> (T, String) {
    // A second live dispatcher makes callsite interest a union re-checked per event, so a parallel
    // test that reached the same callsite first with no subscriber cannot cache it as disabled.
    let _union = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let sink = Sink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer({
            let sink = sink.clone();
            move || sink.clone()
        })
        .finish();
    let out = tracing::subscriber::with_default(subscriber, f);
    let text = sink
        .0
        .lock()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    (out, text)
}

/// A config whose `Fire` action was called `Shoot` in an earlier release.
fn renamed_config() -> InputConfig {
    let mut config = InputConfig::new()
        .action("Fire", ActionKind::Button)
        .binding(Binding::new("Fire", InputSource::key("Space")));
    config
        .action_aliases
        .insert("Shoot".to_owned(), "Fire".to_owned());
    config
}

/// Overrides saved by a build that still called the action `Shoot`.
fn saved_under_old_name() -> String {
    let mut overrides = InputOverrides::default();
    overrides.set(
        "Gameplay",
        "Shoot",
        Binding::new("Shoot", InputSource::key("KeyF")),
    );
    overrides.to_ron()
}

#[test]
fn renamed_action_keeps_saved_rebind() {
    let text = saved_under_old_name();

    // merge_overrides maps the old name even when the overrides were read without aliases.
    let plain = InputOverrides::from_ron(&text).expect("parse");
    let mut config = renamed_config();
    assert_eq!(config.merge_overrides(&plain), 1, "the Fire binding is replaced");
    assert_eq!(config.gameplay().len(), 1);
    assert_eq!(config.gameplay()[0].action, "Fire");
    assert_eq!(config.gameplay()[0].input, InputSource::key("KeyF"));
    assert!(config.gameplay().iter().all(|b| b.action != "Shoot"));

    // Reading with the aliases renames the stored override, so a re-save writes the new name.
    let aliases = renamed_config().action_aliases;
    let mapped = InputOverrides::from_ron_with_aliases(&text, &aliases).expect("parse");
    assert_eq!(mapped.contexts["Gameplay"]["Fire"].action, "Fire");
    assert!(!mapped.contexts["Gameplay"].contains_key("Shoot"));
    let resaved = mapped.to_ron();
    assert!(resaved.contains("\"Fire\""), "{resaved}");
    assert!(!resaved.contains("Shoot"), "{resaved}");

    // An alias chain (Shoot -> Attack -> Fire) resolves to the last name.
    let mut chained = InputConfig::new()
        .action("Fire", ActionKind::Button)
        .binding(Binding::new("Fire", InputSource::key("Space")));
    chained
        .action_aliases
        .insert("Shoot".to_owned(), "Attack".to_owned());
    chained
        .action_aliases
        .insert("Attack".to_owned(), "Fire".to_owned());
    assert_eq!(chained.resolve_action_alias("Shoot"), "Fire");
    assert_eq!(chained.merge_overrides(&plain), 1);
    assert_eq!(chained.gameplay()[0].action, "Fire");

    // A cycle is refused: the config RON does not load, and a config built in code leaves every
    // name on or into the cycle unrenamed instead of landing on an arbitrary member.
    let mut cyclic = InputConfig::new();
    cyclic.action_aliases.insert("A".to_owned(), "B".to_owned());
    cyclic.action_aliases.insert("B".to_owned(), "A".to_owned());
    let err = InputConfig::from_ron(&cyclic.to_ron()).expect_err("an alias cycle is refused");
    assert!(err.contains("cycle"), "{err}");
    assert!(err.contains("\"A\""), "names the cycle: {err}");
    assert_eq!(cyclic.resolve_action_alias("A"), "A");
    assert_eq!(cyclic.resolve_action_alias("B"), "B");
    let mut into = InputConfig::new();
    into.action_aliases.insert("A".to_owned(), "B".to_owned());
    into.action_aliases.insert("B".to_owned(), "C".to_owned());
    into.action_aliases.insert("C".to_owned(), "B".to_owned());
    assert!(
        InputConfig::from_ron(&into.to_ron()).is_err(),
        "a chain into a cycle is refused"
    );
    assert_eq!(into.resolve_action_alias("A"), "A");
    let mut saved_c = InputOverrides::default();
    saved_c.set("Gameplay", "A", Binding::new("A", InputSource::key("KeyA")));
    let mut renamed = saved_c.clone();
    renamed.apply_action_aliases(&into.action_aliases);
    assert!(
        renamed.contexts["Gameplay"].contains_key("A"),
        "a cyclic alias renames nothing"
    );

    // The plugin start-up read: the merged config uses the new name and the live overrides
    // resource holds it, so the next rebind saves the new name.
    let dir = temp_dir("plugin");
    let mut vfs = Vfs::new();
    vfs.mount(MountPoint::User, DirMount::writable(dir.clone()));
    let path = VfsPath::parse(OVERRIDES_PATH).expect("valid path");
    vfs.write_atomic(&path, text.as_bytes()).expect("write overrides");
    let mut app = App::new();
    app.insert_resource(vfs);
    app.add_plugins(InputPlugin::new(renamed_config()));
    let live = app.world().resource::<InputConfig>();
    assert_eq!(live.gameplay()[0].action, "Fire");
    assert_eq!(live.gameplay()[0].input, InputSource::key("KeyF"));
    let held = app.world().resource::<InputOverrides>();
    assert!(held.contexts["Gameplay"].contains_key("Fire"));
    assert!(!held.contexts["Gameplay"].contains_key("Shoot"));
    let _ = std::fs::remove_dir_all(&dir);

    // The aliases round-trip through the config RON; an empty map is left out of the file.
    let ron = renamed_config().to_ron();
    assert_eq!(InputConfig::from_ron(&ron).expect("parse"), renamed_config());
    assert!(!InputConfig::new().to_ron().contains("action_aliases"));
}

#[test]
fn unknown_override_action_warns() {
    let mut overrides = InputOverrides::default();
    overrides.set(
        "Gameplay",
        "Vanished",
        Binding::new("Vanished", InputSource::key("KeyV")),
    );
    overrides.set(
        "Gameplay",
        "Shoot",
        Binding::new("Shoot", InputSource::key("KeyF")),
    );
    let mut config = renamed_config();
    let (_, log) = capture(|| config.merge_overrides(&overrides));
    assert!(log.contains("Vanished"), "unknown action warned: {log}");
    assert!(
        !log.contains("\"Shoot\""),
        "an aliased action is not unknown: {log}"
    );
    assert_eq!(log.matches("Vanished").count(), 1, "one line: {log}");

    // Per-device overrides warn the same way.
    let mut slotted = InputOverrides::default();
    slotted.set_slot(
        "Gameplay",
        "Gone",
        regia_input::RebindSlot::KeyboardMouse,
        vec![Binding::new("Gone", InputSource::key("KeyG"))],
    );
    let mut config = renamed_config();
    let (_, log) = capture(|| config.merge_overrides(&slotted));
    assert!(log.contains("Gone"), "unknown slotted action warned: {log}");
}
