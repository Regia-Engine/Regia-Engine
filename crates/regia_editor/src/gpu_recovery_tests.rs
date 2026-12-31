// SPDX-License-Identifier: MPL-2.0
use super::*;

fn world_with_config(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::editor_prefs::EditorConfigPaths::at(dir));
    world
}

fn loss() -> Loss {
    Loss {
        reason: "unknown".to_owned(),
        message: "reset".to_owned(),
    }
}

fn text(arguments: &[OsString]) -> Vec<String> {
    arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

fn os(arguments: &[&str]) -> Vec<OsString> {
    arguments.iter().map(OsString::from).collect()
}

#[test]
fn a_document_goes_to_the_recovery_folder_and_the_original_keeps_its_bytes() {
    let dir = regia_test_utils::unique_temp_dir("gpu-recovery-doc");
    let original = dir.join("rock.regiamat.ron");
    std::fs::write(&original, b"old").expect("original");
    let mut world = world_with_config(&dir);
    let documents = vec![
        DocSnapshot {
            key: DocKey::new("material", Some(&original)),
            bytes: b"new".to_vec(),
        },
        DocSnapshot {
            key: DocKey::new("material", None),
            bytes: b"untitled".to_vec(),
        },
    ];
    let event = handle_loss(&mut world, &loss(), documents);
    assert_eq!(event.action, "restart");
    assert_eq!(event.failed, Vec::<String>::new());
    assert_eq!(event.saved.len(), 2, "{event:?}");
    let folder = event.folder.clone().expect("a folder");
    let mut found: Vec<Vec<u8>> = event
        .saved
        .iter()
        .map(|key| std::fs::read(folder.join(key)).expect("a saved document"))
        .collect();
    found.sort();
    assert_eq!(found, [b"new".to_vec(), b"untitled".to_vec()]);
    assert_eq!(std::fs::read(&original).expect("original"), b"old");
    assert_eq!(read_record(&folder.join(FOLDER_RECORD)), Some(event.clone()));

    // A second loss never writes into the first folder.
    let second = handle_loss(
        &mut world,
        &loss(),
        vec![DocSnapshot {
            key: DocKey::new("material", None),
            bytes: b"later".to_vec(),
        }],
    );
    assert_ne!(second.folder, event.folder);
}

#[test]
fn a_loss_with_nothing_unsaved_makes_no_folder() {
    let dir = regia_test_utils::unique_temp_dir("gpu-recovery-clean");
    let mut world = world_with_config(&dir);
    let event = handle_loss(&mut world, &loss(), Vec::new());
    assert_eq!(event.folder, None);
    assert_eq!(read_record(&recovery_root(&world).join(LAST_RECORD)), Some(event));
}

#[test]
fn a_second_loss_after_a_restart_ends_the_editor() {
    let dir = regia_test_utils::unique_temp_dir("gpu-recovery-twice");
    let mut world = world_with_config(&dir);
    let first = handle_loss(&mut world, &loss(), Vec::new());
    assert!(relaunch(&world, &first).is_some());

    let mut next = world_with_config(&dir);
    begin(&mut next, Some(first));
    let second = handle_loss(&mut next, &loss(), Vec::new());
    assert_eq!(second.action, "exit");
    assert!(relaunch(&next, &second).is_none());
}

#[test]
fn the_next_normal_start_tells_the_user_once() {
    let dir = regia_test_utils::unique_temp_dir("gpu-recovery-told");
    let mut world = world_with_config(&dir);
    let event = handle_loss(&mut world, &loss(), Vec::new());
    let told = |world: &World| {
        world
            .get_resource::<GpuRecovery>()
            .and_then(|state| state.last.clone())
    };
    let mut next = world_with_config(&dir);
    begin(&mut next, None);
    assert_eq!(told(&next), Some(event));
    assert!(next.get_resource::<Notifications>().is_some());
    let mut after = world_with_config(&dir);
    begin(&mut after, None);
    assert_eq!(told(&after), None);
}

#[test]
fn the_restart_arguments_replace_the_project_and_the_earlier_loss() {
    let event = LossEvent {
        backend: Some("vulkan".to_owned()),
        action: "restart".to_owned(),
        saved: vec!["a.ron".to_owned()],
        ..LossEvent::default()
    };
    let relaunch = Relaunch {
        event: event.clone(),
        project: Some(PathBuf::from("/work/new")),
    };
    let arguments = relaunch.arguments(os(&["--headless", "--project", "/work/old", RESTART_FLAG, "{}"]));
    let arguments = text(&arguments);
    assert_eq!(
        arguments[..4],
        ["--headless", "--project", "/work/new", RESTART_FLAG]
    );
    assert_eq!(arguments.len(), 5);
    let carried: LossEvent = serde_json::from_str(&arguments[4]).expect("the event");
    assert_eq!(
        carried,
        LossEvent {
            saved: Vec::new(),
            ..event
        }
    );
    assert_eq!(
        text(&crate::safe_mode::normal_arguments(os(&[
            RESTART_FLAG,
            "{}",
            "p"
        ]))),
        ["p", "--normal-mode"]
    );
    assert_eq!(take_restart(Some("not json")), None);
    assert_eq!(take_restart(None), None);
}

#[test]
fn another_panic_is_not_taken_for_a_lost_device() {
    let caught = catch_unwind(|| guard(|| panic!("index out of bounds")));
    assert!(caught.is_err());
}

#[test]
fn folder_names_stay_inside_the_recovery_root() {
    assert_eq!(file_name("../my game"), "my-game");
    assert_eq!(file_name(".."), "untitled");
}
