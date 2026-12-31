// SPDX-License-Identifier: MPL-2.0
//! Bone naming conventions (`docs/specs/85-retarget-crowds.md` § 2.5): each table maps generated
//! skeletons to the retarget roles, detection picks the right table or reports a tie, and a clip
//! retargeted through a table equals one retargeted through a hand-made map.

use std::collections::{BTreeMap, BTreeSet};

use regia_animation::bone_naming::{
    BONE_NAMINGS, BoneNaming, NamingChoice, NamingMap, detect_naming, map_skeleton, map_skeleton_in,
};
use regia_animation::demo_rig::{DemoGait, DemoRig, RigNaming, demo_humanoid, demo_locomotion};
use regia_animation::retarget::{HumanoidBone, RetargetProfile, Retargeter};
use regia_animation::skeleton::LocalBind;
use regia_animation::{RetargetOptions, Skeleton};

/// Expected role → canonical demo joint index.
const ROLES: [(&str, usize); 19] = [
    ("hips", 1),
    ("spine", 2),
    ("chest", 3),
    ("neck", 4),
    ("head", 5),
    ("leftUpperArm", 6),
    ("leftLowerArm", 7),
    ("leftHand", 8),
    ("rightUpperArm", 9),
    ("rightLowerArm", 10),
    ("rightHand", 11),
    ("leftUpperLeg", 12),
    ("leftLowerLeg", 13),
    ("leftFoot", 14),
    ("leftToes", 15),
    ("rightUpperLeg", 16),
    ("rightLowerLeg", 17),
    ("rightFoot", 18),
    ("rightToes", 19),
];

/// The demo naming each shipped convention describes.
const SHIPPED: [(&str, RigNaming); 4] = [
    ("namespaced_camel", RigNaming::Mixamo),
    ("snake_side_suffix", RigNaming::Game),
    ("spaced_side_letter", RigNaming::Biped),
    ("side_prefix_snake", RigNaming::Plain),
];

/// The five finger names and the three joint names of each, as the roles spell them.
const FINGERS: [(&str, [&str; 3]); 5] = [
    ("Thumb", ["Metacarpal", "Proximal", "Distal"]),
    ("Index", ["Proximal", "Intermediate", "Distal"]),
    ("Middle", ["Proximal", "Intermediate", "Distal"]),
    ("Ring", ["Proximal", "Intermediate", "Distal"]),
    ("Little", ["Proximal", "Intermediate", "Distal"]),
];

/// A made-up convention no exporter uses: a table is all a new naming needs.
static TEST_PRESET: [BoneNaming; 1] = [BoneNaming {
    id: "test_preset",
    label: "Test preset",
    prefixes: &["unit"],
    sides: ["lt", "rt"],
    spine: &["torso_a", "torso_b", "torso_c"],
    bones: &[
        ("hips", &["base"]),
        ("neck", &["stalk"]),
        ("head", &["skull"]),
        ("*Shoulder", &["yoke_*"]),
        ("*UpperArm", &["humerus_*"]),
        ("*LowerArm", &["ulna_*"]),
        ("*Hand", &["palm_*"]),
        ("*UpperLeg", &["femur_*"]),
        ("*LowerLeg", &["tibia_*"]),
        ("*Foot", &["tarsus_*"]),
        ("*Toes", &["digits_*"]),
    ],
    twist: &["spin"],
}];

/// The demo joints spelled in the test preset (`Unit7_…`, mixed case and separators).
const TEST_PRESET_NAMES: [&str; 20] = [
    "Unit7",
    "Unit7_Base",
    "Unit7_Torso.A",
    "Unit7_Torso.B",
    "Unit7_Stalk",
    "Unit7_Skull",
    "Unit7_Humerus.LT",
    "Unit7_Ulna.LT",
    "Unit7_Palm.LT",
    "Unit7_Humerus.RT",
    "Unit7_Ulna.RT",
    "Unit7_Palm.RT",
    "Unit7_Femur.LT",
    "Unit7_Tibia.LT",
    "Unit7_Tarsus.LT",
    "Unit7_Digits.LT",
    "Unit7_Femur.RT",
    "Unit7_Tibia.RT",
    "Unit7_Tarsus.RT",
    "Unit7_Digits.RT",
];

fn rig(rig: DemoRig) -> Skeleton {
    demo_humanoid(&rig).expect("demo rig")
}

fn named_rig(naming: RigNaming, extra_joints: bool) -> Skeleton {
    rig(DemoRig {
        naming,
        extra_joints,
        ..DemoRig::default()
    })
}

/// The demo rig with other joint names.
fn renamed(names: [&str; 20]) -> Skeleton {
    let base = rig(DemoRig::default());
    Skeleton::from_local_bind(
        names.iter().map(|n| n.to_string()).collect(),
        base.parents.clone(),
        base.bind_pose.clone(),
    )
    .expect("skeleton")
}

/// `base` with `(name, parent index)` joints appended.
fn with_joints(base: &Skeleton, extra: &[(String, usize)]) -> Skeleton {
    let mut names = base.joint_names.clone();
    let mut parents = base.parents.clone();
    let mut bind = base.bind_pose.clone();
    for (name, parent) in extra {
        names.push(name.clone());
        parents.push(Some(*parent as u32));
        bind.push(LocalBind::default());
    }
    Skeleton::from_local_bind(names, parents, bind).expect("skeleton")
}

fn choice(id: &str) -> NamingChoice {
    NamingChoice::parse(id).expect("known id")
}

fn assert_demo_roles(map: &NamingMap, skeleton: &Skeleton, what: &str) {
    for (role, joint) in ROLES {
        assert_eq!(
            map.profile.roles.get(role).map(String::as_str),
            Some(skeleton.joint_names[joint].as_str()),
            "{what}: role {role}"
        );
    }
}

#[test]
fn naming_preset_maps_every_required_role() {
    assert_eq!(
        BONE_NAMINGS.iter().map(|n| n.id).collect::<Vec<_>>(),
        SHIPPED.map(|(id, _)| id),
        "every shipped convention has a generated skeleton here"
    );
    for (id, naming) in SHIPPED {
        let sk = named_rig(naming, false);
        let map = map_skeleton(&sk, choice(id));
        assert_eq!(map.convention, Some(id));
        assert_eq!(map.score, 1.0, "{id}");
        assert_eq!(map.profile.missing_humanoid_roles(), vec![], "{id}");
        assert!(map.guessed.is_empty(), "{id}: the table names every role itself");
        assert_demo_roles(&map, &sk, id);
        assert_eq!(map.unmapped, vec![sk.joint_names[0].clone()], "{id}: the root");
    }
}

#[test]
fn naming_table_alone_adds_a_convention() {
    let sk = renamed(TEST_PRESET_NAMES);
    let picked = NamingChoice::parse_in("test_preset", &TEST_PRESET).expect("id in the table");
    for choice in [picked, NamingChoice::Auto] {
        let map = map_skeleton_in(&sk, choice, &TEST_PRESET);
        assert_eq!(map.convention, Some("test_preset"));
        assert_eq!(map.score, 1.0);
        assert!(map.guessed.is_empty());
        assert_demo_roles(&map, &sk, "test preset");
    }
}

#[test]
fn naming_auto_picks_the_right_convention() {
    for (id, naming) in SHIPPED {
        for extra in [false, true] {
            let sk = named_rig(naming, extra);
            let map = map_skeleton(&sk, NamingChoice::Auto);
            assert_eq!(map.convention, Some(id), "{naming:?}");
            assert_eq!(map.score, 1.0);
            assert!(map.tied.is_empty());
            // Auto keeps every role the name rules give.
            for (role, joint) in RetargetProfile::guess_humanoid(&sk).roles {
                assert_eq!(map.profile.roles.get(&role), Some(&joint), "{id}: {role}");
            }
        }
    }
}

#[test]
fn naming_auto_reads_prefixes_and_namespaces() {
    for prefix in [
        "",
        "mixamorig_",
        "mixamorig1:",
        "mixamorig12_",
        "mixamorig",
        "Hero|mixamorig:",
    ] {
        let mut sk = named_rig(RigNaming::Mixamo, false);
        for name in &mut sk.joint_names {
            *name = name.replace("mixamorig:", prefix);
        }
        let map = map_skeleton(&sk, NamingChoice::Auto);
        assert_eq!(map.convention, Some("namespaced_camel"), "prefix {prefix:?}");
        assert_demo_roles(&map, &sk, prefix);
    }
    let mut sk = named_rig(RigNaming::Biped, false);
    for name in &mut sk.joint_names {
        *name = name.replace("Bip01", "Bip001").replace(' ', "_");
    }
    let map = map_skeleton(&sk, NamingChoice::Auto);
    assert_eq!(map.convention, Some("spaced_side_letter"));
    assert_demo_roles(&map, &sk, "Bip001_");
}

#[test]
fn naming_auto_reports_a_tie() {
    // One skeleton holding two whole characters of two conventions.
    let mut both = named_rig(RigNaming::Mixamo, false);
    let other = named_rig(RigNaming::Game, false);
    let base = both.len() as u32;
    both.joint_names.extend(other.joint_names.iter().cloned());
    both.parents
        .extend(other.parents.iter().map(|p| p.map(|p| p + base)));
    both.bind_pose.extend(other.bind_pose.iter().copied());
    let sk = Skeleton::from_local_bind(both.joint_names, both.parents, both.bind_pose).expect("skeleton");

    let map = map_skeleton(&sk, NamingChoice::Auto);
    assert_eq!(map.convention, None, "a tie is not guessed");
    assert_eq!(map.tied, vec!["namespaced_camel", "snake_side_suffix"]);
    assert_eq!(map.score, 1.0, "the score both reached");
    assert_eq!(
        map.profile.roles,
        RetargetProfile::guess_humanoid(&sk).roles,
        "a tie maps by the name rules"
    );
    // Naming one of the two settles it.
    let map = map_skeleton(&sk, choice("snake_side_suffix"));
    assert_eq!(map.convention, Some("snake_side_suffix"));
    assert!(map.tied.is_empty());
    assert_eq!(map.profile.roles["leftUpperArm"], "upperarm_l");
}

#[test]
fn naming_auto_leaves_an_unknown_naming_to_the_name_rules() {
    let sk = renamed([
        "Genesis8Male",
        "hip",
        "abdomenLower",
        "chestUpper",
        "neckLower",
        "head",
        "lShldrBend",
        "lForearmBend",
        "lHand",
        "rShldrBend",
        "rForearmBend",
        "rHand",
        "lThighBend",
        "lShin",
        "lFoot",
        "lToe",
        "rThighBend",
        "rShin",
        "rFoot",
        "rToe",
    ]);
    let map = map_skeleton(&sk, NamingChoice::Auto);
    assert_eq!(map.convention, None);
    assert!(map.tied.is_empty());
    assert!(map.score < 0.5, "{}", map.score);
    assert_eq!(map.profile.roles, RetargetProfile::guess_humanoid(&sk).roles);
    assert_eq!(map.guessed.len(), map.profile.roles.len());
    // A convention that does not fit keeps its id and its low score; the rules fill the roles.
    let forced = map_skeleton(&sk, choice("snake_side_suffix"));
    assert_eq!(forced.convention, Some("snake_side_suffix"));
    assert!(forced.score < 0.5);
    assert_demo_roles(&forced, &sk, "forced");
}

#[test]
fn naming_preset_ignores_extra_bones() {
    for (id, naming) in SHIPPED {
        let sk = named_rig(naming, true);
        let map = map_skeleton(&sk, choice(id));
        assert_demo_roles(&map, &sk, id);
        for extra in &sk.joint_names[20..] {
            assert_eq!(map.role_of(extra), None, "{id}: {extra} takes no role");
            let twist = extra.contains("twist");
            assert_eq!(map.twist.contains(extra), twist, "{id}: {extra}");
            assert_eq!(map.unmapped.contains(extra), !twist, "{id}: {extra}");
        }
    }
}

#[test]
fn naming_preset_reports_twist_bones() {
    for (id, naming, twist) in [
        ("namespaced_camel", RigNaming::Mixamo, "mixamorig:LeftForeArmRoll"),
        ("snake_side_suffix", RigNaming::Game, "upperarm_twist_02_r"),
        ("spaced_side_letter", RigNaming::Biped, "Bip01 L ForeTwist1"),
        ("side_prefix_snake", RigNaming::Plain, "left_forearm_twist"),
    ] {
        let sk = with_joints(&named_rig(naming, false), &[(twist.to_string(), 7)]);
        let map = map_skeleton(&sk, choice(id));
        assert_eq!(map.twist, vec![twist.to_string()], "{id}");
        assert_eq!(map.role_of(twist), None, "{id}");
        assert_demo_roles(&map, &sk, id);
    }
}

/// `convention`'s spelling of a finger joint (`finger` 0 = thumb, `joint` 0 = nearest the hand).
fn finger_name(convention: &str, left: bool, finger: usize, joint: usize) -> String {
    let n = joint + 1;
    match convention {
        "namespaced_camel" => {
            let side = if left { "Left" } else { "Right" };
            let name = ["Thumb", "Index", "Middle", "Ring", "Pinky"][finger];
            format!("mixamorig:{side}Hand{name}{n}")
        }
        "snake_side_suffix" => {
            let side = if left { "l" } else { "r" };
            let name = ["thumb", "index", "middle", "ring", "pinky"][finger];
            format!("{name}_0{n}_{side}")
        }
        "spaced_side_letter" => {
            let side = if left { "L" } else { "R" };
            let suffix = if joint == 0 {
                String::new()
            } else {
                joint.to_string()
            };
            format!("Bip01 {side} Finger{finger}{suffix}")
        }
        "side_prefix_snake" => {
            let side = if left { "left" } else { "right" };
            let name = ["thumb", "index", "middle", "ring", "little"][finger];
            format!("{side}_{name}_{n}")
        }
        other => panic!("no finger names for {other}"),
    }
}

#[test]
fn naming_preset_maps_fingers_and_shoulders_on_their_own_side() {
    for (id, naming) in SHIPPED {
        let base = named_rig(naming, false);
        let mut extra: Vec<(String, usize)> = Vec::new();
        let mut expected: BTreeMap<String, String> = BTreeMap::new();
        for (left, hand) in [(false, 11), (true, 8)] {
            let side = if left { "left" } else { "right" };
            let shoulder = match (id, left) {
                ("namespaced_camel", true) => "mixamorig:LeftShoulder",
                ("namespaced_camel", false) => "mixamorig:RightShoulder",
                ("snake_side_suffix", true) => "clavicle_l",
                ("snake_side_suffix", false) => "clavicle_r",
                ("spaced_side_letter", true) => "Bip01 L Clavicle",
                ("spaced_side_letter", false) => "Bip01 R Clavicle",
                (_, true) => "left_shoulder",
                (_, false) => "right_shoulder",
            };
            expected.insert(format!("{side}Shoulder"), shoulder.to_string());
            extra.push((shoulder.to_string(), 3));
            for (f, (finger, joints)) in FINGERS.iter().enumerate() {
                for (j, joint) in joints.iter().enumerate() {
                    let name = finger_name(id, left, f, j);
                    expected.insert(format!("{side}{finger}{joint}"), name.clone());
                    let parent = if j == 0 {
                        hand
                    } else {
                        base.len() + extra.len() - 1
                    };
                    extra.push((name, parent));
                }
            }
        }
        let sk = with_joints(&base, &extra);
        let map = map_skeleton(&sk, choice(id));
        assert_demo_roles(&map, &sk, id);
        for (role, joint) in &expected {
            assert_eq!(map.profile.roles.get(role), Some(joint), "{id}: role {role}");
        }
        assert_eq!(map.profile.roles.len(), ROLES.len() + expected.len(), "{id}");
        assert_eq!(map.unmapped, vec![sk.joint_names[0].clone()], "{id}");
        assert_eq!(
            map_skeleton(&sk, NamingChoice::Auto).profile,
            map.profile,
            "{id}: auto agrees"
        );
    }
}

#[test]
fn naming_map_round_trips_to_the_source_names() {
    for (id, naming) in SHIPPED {
        let sk = named_rig(naming, true);
        let map = map_skeleton(&sk, choice(id));
        let joints: BTreeSet<&String> = map.profile.roles.values().collect();
        assert_eq!(joints.len(), map.profile.roles.len(), "{id}: one role per joint");
        for (role, joint) in &map.profile.roles {
            assert_eq!(map.role_of(joint), Some(role.as_str()), "{id}");
        }
        // Source → role → source over every joint: the role-less ones are all accounted for.
        let mut back: Vec<&String> = map.profile.roles.values().collect();
        back.extend(&map.twist);
        back.extend(&map.unmapped);
        back.sort();
        let mut all: Vec<&String> = sk.joint_names.iter().collect();
        all.sort();
        assert_eq!(back, all, "{id}");
    }
}

#[test]
fn naming_long_spine_gives_the_top_joint_the_upper_chest() {
    let names = ["spine_01", "spine_02", "spine_03", "spine_04", "spine_05"];
    let mut joints = vec!["root".to_string(), "pelvis".to_string()];
    joints.extend(names.iter().map(|n| n.to_string()));
    joints.extend(["neck_01".to_string(), "head".to_string()]);
    let parents = (0..joints.len() as u32).map(|i| i.checked_sub(1)).collect();
    let bind = vec![LocalBind::default(); joints.len()];
    let sk = Skeleton::from_local_bind(joints, parents, bind).expect("skeleton");
    let map = map_skeleton(&sk, choice("snake_side_suffix"));
    for (role, joint) in [
        ("spine", "spine_01"),
        ("chest", "spine_02"),
        ("upperChest", "spine_05"),
    ] {
        assert_eq!(map.profile.roles[role], joint);
    }
    assert_eq!(map.unmapped, ["root", "spine_03", "spine_04"]);
}

#[test]
fn naming_clip_through_a_preset_equals_a_hand_made_map() {
    let target = rig(DemoRig {
        size: 1.3,
        a_pose: true,
        ..DemoRig::default()
    });
    for (id, naming) in SHIPPED {
        let source = rig(DemoRig {
            naming,
            rolled_frames: true,
            extra_joints: true,
            ..DemoRig::default()
        });
        let clips = demo_locomotion(&source, &DemoGait::standard());
        let by_hand = |sk: &Skeleton| RetargetProfile {
            roles: ROLES
                .iter()
                .map(|(role, joint)| (role.to_string(), sk.joint_names[*joint].clone()))
                .collect(),
        };
        let options = RetargetOptions::default();
        let hand = Retargeter::with_options(&source, &by_hand(&source), &target, &by_hand(&target), &options)
            .expect("hand-made map");
        let preset = Retargeter::with_options(
            &source,
            &map_skeleton(&source, choice(id)).profile,
            &target,
            &map_skeleton(&target, NamingChoice::Auto).profile,
            &options,
        )
        .expect("preset map");
        assert!(!clips.is_empty());
        for clip in &clips {
            assert_eq!(
                preset.retarget_clip(clip),
                hand.retarget_clip(clip),
                "{id}: {}",
                clip.name
            );
        }
    }
}

#[test]
fn naming_unknown_id_is_refused_with_the_known_ids() {
    let err = NamingChoice::parse("no_such_naming").expect_err("unknown");
    assert_eq!(err.code(), "bone_naming_unknown");
    let text = err.to_string();
    assert!(text.contains("no_such_naming") && text.contains("auto"), "{text}");
    for (id, _) in SHIPPED {
        assert!(text.contains(id), "{text}");
        assert_eq!(choice(id).id(), id);
    }
    assert_eq!(choice("auto"), NamingChoice::Auto);
    assert_eq!(choice(""), NamingChoice::Auto, "an empty value is the default");
    assert_eq!(NamingChoice::Auto.id(), "auto");
}

#[test]
fn naming_tables_are_well_formed() {
    let required: Vec<&str> = HumanoidBone::ALL
        .into_iter()
        .filter(|b| b.required())
        .map(HumanoidBone::name)
        .collect();
    let mut ids = BTreeSet::new();
    for naming in BONE_NAMINGS.iter().chain(&TEST_PRESET) {
        assert!(ids.insert(naming.id), "{} twice", naming.id);
        assert_ne!(naming.id, "auto");
        assert!(naming.id.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
        assert_eq!(naming.problems(), Vec::<String>::new(), "{}", naming.id);
        let roles: BTreeSet<String> = naming.roles();
        for role in &required {
            assert!(roles.contains(*role), "{}: no names for {role}", naming.id);
        }
    }
}

#[test]
fn naming_detection_survives_odd_skeletons() {
    let empty = Skeleton::default();
    let map = map_skeleton(&empty, NamingChoice::Auto);
    assert_eq!((map.convention, map.score), (None, 0.0));
    assert!(map.profile.roles.is_empty() && map.unmapped.is_empty());
    // Names of separators only, repeated names and a parent list that is too short.
    let odd = Skeleton {
        joint_names: ["", ":", "|", "___", "Bip01", "mixamorig", "hips", "hips", "é_l"]
            .map(String::from)
            .to_vec(),
        parents: vec![None, Some(0)],
        ..Skeleton::default()
    };
    let detection = detect_naming(&odd, BONE_NAMINGS);
    assert_eq!(detection.scores.len(), BONE_NAMINGS.len());
    assert_eq!(detection.best, None);
    let map = map_skeleton(&odd, choice("side_prefix_snake"));
    assert_eq!(map.profile.roles["hips"], "hips");
}
