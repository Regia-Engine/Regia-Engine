// SPDX-License-Identifier: MPL-2.0
//! Bone naming conventions: tables that map the joint names of a known exporter naming to the
//! retarget roles (`docs/specs/85-retarget-crowds.md` § 2.5).
//!
//! A [`BoneNaming`] is data: prefixes, the spelling of left and right, and one row of name patterns
//! per role. [`BONE_NAMINGS`] holds the shipped tables; adding a row there adds a convention.
//! [`detect_naming`] scores a skeleton against every table, and [`map_skeleton`] fills a
//! [`RetargetProfile`] from the chosen or detected table first and from
//! [`RetargetProfile::guess_humanoid`] for the roles the table leaves open.
//!
//! Left and right are written as `*` on both sides of a row (`"*Hand"` ← `"hand_*"`), so one row
//! covers both sides and cannot swap them.
//!
//! The finger roles are the VRM 1.0 names (`leftIndexProximal`). They are ordinary named roles of a
//! profile, not [`HumanoidBone`]s.

use std::collections::{BTreeMap, BTreeSet};

use crate::retarget::{HumanoidBone, RetargetProfile, depths, is_ancestor, name_tokens};
use crate::skeleton::Skeleton;

/// The id of [`NamingChoice::Auto`]: detect the convention, then fall back to the name rules.
pub const BONE_NAMING_AUTO: &str = "auto";

/// One naming convention. Patterns are written normalized: lower case, words joined by one `_`
/// ([`BoneNaming::problems`] checks a table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoneNaming {
    /// The id written in `.meta` settings and reports.
    pub id: &'static str,
    /// A short label for lists in the editor.
    pub label: &'static str,
    /// Prefix words an exporter puts before every name. Digits and one separator after the word
    /// belong to the prefix (`bip` covers `Bip01 ` and `Bip001_`). A name also matches without it.
    pub prefixes: &'static [&'static str],
    /// What `*` stands for in a pattern: the left spelling, then the right one.
    pub sides: [&'static str; 2],
    /// Spine joint names in any order. The joints between the hips and the neck take `spine`,
    /// `chest` and `upperChest` by height, by the rule of [`RetargetProfile::guess_humanoid`].
    pub spine: &'static [&'static str],
    /// Role → name patterns. `*` in the role stands for `left` and `right`.
    pub bones: &'static [(&'static str, &'static [&'static str])],
    /// Name words that mark a twist joint. A twist joint never takes a role; it is reported.
    pub twist: &'static [&'static str],
}

/// The finger rows of a convention, from its fifteen joint patterns (thumb, index, middle, ring,
/// little; nearest the hand first), after the convention's own body rows.
macro_rules! bones {
    (
        body: [$($body:expr),* $(,)?],
        thumb: [$t1:expr, $t2:expr, $t3:expr],
        index: [$i1:expr, $i2:expr, $i3:expr],
        middle: [$m1:expr, $m2:expr, $m3:expr],
        ring: [$r1:expr, $r2:expr, $r3:expr],
        little: [$l1:expr, $l2:expr, $l3:expr] $(,)?
    ) => {
        &[
            $($body,)*
            ("*ThumbMetacarpal", &$t1),
            ("*ThumbProximal", &$t2),
            ("*ThumbDistal", &$t3),
            ("*IndexProximal", &$i1),
            ("*IndexIntermediate", &$i2),
            ("*IndexDistal", &$i3),
            ("*MiddleProximal", &$m1),
            ("*MiddleIntermediate", &$m2),
            ("*MiddleDistal", &$m3),
            ("*RingProximal", &$r1),
            ("*RingIntermediate", &$r2),
            ("*RingDistal", &$r3),
            ("*LittleProximal", &$l1),
            ("*LittleIntermediate", &$l2),
            ("*LittleDistal", &$l3),
        ]
    };
}

/// The shipped conventions, in the order detection lists them.
pub static BONE_NAMINGS: &[BoneNaming] = &[
    // `mixamorig:LeftForeArm`: a namespace, then joined words with the side spelled out in front.
    BoneNaming {
        id: "namespaced_camel",
        label: "Namespace and joined words (rig:LeftForeArm)",
        prefixes: &["mixamorig"],
        sides: ["left", "right"],
        spine: &["spine", "spine1", "spine2", "spine3"],
        bones: bones! {
            body: [
                ("hips", &["hips"]),
                ("neck", &["neck"]),
                ("head", &["head"]),
                ("*Shoulder", &["*shoulder"]),
                ("*UpperArm", &["*arm"]),
                ("*LowerArm", &["*forearm"]),
                ("*Hand", &["*hand"]),
                ("*UpperLeg", &["*upleg"]),
                ("*LowerLeg", &["*leg"]),
                ("*Foot", &["*foot"]),
                ("*Toes", &["*toebase"]),
            ],
            thumb: [["*handthumb1"], ["*handthumb2"], ["*handthumb3"]],
            index: [["*handindex1"], ["*handindex2"], ["*handindex3"]],
            middle: [["*handmiddle1"], ["*handmiddle2"], ["*handmiddle3"]],
            ring: [["*handring1"], ["*handring2"], ["*handring3"]],
            little: [["*handpinky1"], ["*handpinky2"], ["*handpinky3"]],
        },
        twist: &["twist", "roll"],
    },
    // `lowerarm_l`: lower-case words with the side letter at the end.
    BoneNaming {
        id: "snake_side_suffix",
        label: "Lower case, side letter last (lowerarm_l)",
        prefixes: &[],
        sides: ["l", "r"],
        spine: &["spine_01", "spine_02", "spine_03", "spine_04", "spine_05"],
        bones: bones! {
            body: [
                ("hips", &["pelvis"]),
                ("neck", &["neck_01"]),
                ("head", &["head"]),
                ("*Shoulder", &["clavicle_*"]),
                ("*UpperArm", &["upperarm_*"]),
                ("*LowerArm", &["lowerarm_*"]),
                ("*Hand", &["hand_*"]),
                ("*UpperLeg", &["thigh_*"]),
                ("*LowerLeg", &["calf_*"]),
                ("*Foot", &["foot_*"]),
                ("*Toes", &["ball_*"]),
            ],
            thumb: [["thumb_01_*"], ["thumb_02_*"], ["thumb_03_*"]],
            index: [["index_01_*"], ["index_02_*"], ["index_03_*"]],
            middle: [["middle_01_*"], ["middle_02_*"], ["middle_03_*"]],
            ring: [["ring_01_*"], ["ring_02_*"], ["ring_03_*"]],
            little: [["pinky_01_*"], ["pinky_02_*"], ["pinky_03_*"]],
        },
        twist: &["twist", "roll"],
    },
    // `Bip01 L Forearm`: a numbered prefix, the side letter, then the bone; fingers by number.
    BoneNaming {
        id: "spaced_side_letter",
        label: "Numbered prefix, side letter first (Bip01 L Forearm)",
        prefixes: &["bip"],
        sides: ["l", "r"],
        spine: &["spine", "spine1", "spine2", "spine3", "spine4"],
        bones: bones! {
            body: [
                ("hips", &["pelvis"]),
                ("neck", &["neck"]),
                ("head", &["head"]),
                ("*Shoulder", &["*_clavicle"]),
                ("*UpperArm", &["*_upperarm"]),
                ("*LowerArm", &["*_forearm"]),
                ("*Hand", &["*_hand"]),
                ("*UpperLeg", &["*_thigh"]),
                ("*LowerLeg", &["*_calf"]),
                ("*Foot", &["*_foot"]),
                ("*Toes", &["*_toe0"]),
            ],
            thumb: [["*_finger0"], ["*_finger01"], ["*_finger02"]],
            index: [["*_finger1"], ["*_finger11"], ["*_finger12"]],
            middle: [["*_finger2"], ["*_finger21"], ["*_finger22"]],
            ring: [["*_finger3"], ["*_finger31"], ["*_finger32"]],
            little: [["*_finger4"], ["*_finger41"], ["*_finger42"]],
        },
        twist: &["twist", "roll"],
    },
    // `left_forearm`: the side spelled out in front of lower-case words.
    BoneNaming {
        id: "side_prefix_snake",
        label: "Lower case, side word first (left_forearm)",
        prefixes: &[],
        sides: ["left", "right"],
        spine: &["spine", "chest", "upper_chest"],
        bones: bones! {
            body: [
                ("hips", &["hips"]),
                ("neck", &["neck"]),
                ("head", &["head"]),
                ("*Shoulder", &["*_shoulder", "*_clavicle"]),
                ("*UpperArm", &["*_upper_arm"]),
                ("*LowerArm", &["*_forearm", "*_lower_arm"]),
                ("*Hand", &["*_hand"]),
                ("*UpperLeg", &["*_thigh", "*_upper_leg"]),
                ("*LowerLeg", &["*_calf", "*_shin", "*_lower_leg"]),
                ("*Foot", &["*_foot"]),
                ("*Toes", &["*_toes", "*_toe"]),
            ],
            thumb: [["*_thumb_1", "*_thumb_01"], ["*_thumb_2", "*_thumb_02"], ["*_thumb_3", "*_thumb_03"]],
            index: [["*_index_1", "*_index_01"], ["*_index_2", "*_index_02"], ["*_index_3", "*_index_03"]],
            middle: [
                ["*_middle_1", "*_middle_01"],
                ["*_middle_2", "*_middle_02"],
                ["*_middle_3", "*_middle_03"]
            ],
            ring: [["*_ring_1", "*_ring_01"], ["*_ring_2", "*_ring_02"], ["*_ring_3", "*_ring_03"]],
            little: [
                ["*_little_1", "*_little_01", "*_pinky_1", "*_pinky_01"],
                ["*_little_2", "*_little_02", "*_pinky_2", "*_pinky_02"],
                ["*_little_3", "*_little_03", "*_pinky_3", "*_pinky_03"]
            ],
        },
        twist: &["twist", "roll"],
    },
];

/// `name` as patterns are written: the part after the last namespace mark (`:` or `|`), ASCII lower
/// case, every run of other characters one `_`, none at the ends.
fn normalize(name: &str) -> String {
    let local = name.rsplit([':', '|']).next().unwrap_or_default();
    let mut out = String::with_capacity(local.len());
    for c in local.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    if out.ends_with('_') {
        out.pop();
    }
    out
}

/// What a joint name means in one convention.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Meaning {
    /// One of the convention's spine joints; its role depends on the others.
    Spine,
    /// A role.
    Role(String),
}

impl BoneNaming {
    /// Both sides of a row, or the row itself when it has no `*`: `(role, pattern)`.
    fn expand(&self, role: &str, pattern: &str) -> Vec<(String, String)> {
        if role.contains('*') {
            ["left", "right"]
                .iter()
                .zip(self.sides)
                .map(|(side, spelling)| (role.replace('*', side), pattern.replace('*', spelling)))
                .collect()
        } else {
            vec![(role.to_string(), pattern.to_string())]
        }
    }

    /// Normalized name → meaning, for every name of the table.
    fn names(&self) -> BTreeMap<String, Meaning> {
        let mut names = BTreeMap::new();
        for (role, patterns) in self.bones {
            for pattern in *patterns {
                for (role, name) in self.expand(role, pattern) {
                    names.insert(name, Meaning::Role(role));
                }
            }
        }
        for name in self.spine {
            names.insert((*name).to_string(), Meaning::Spine);
        }
        names
    }

    /// Every role the table names, the spine roles included.
    #[must_use]
    pub fn roles(&self) -> BTreeSet<String> {
        let mut roles: BTreeSet<String> = self
            .bones
            .iter()
            .flat_map(|(role, _)| self.expand(role, ""))
            .map(|(role, _)| role)
            .collect();
        roles.extend(
            SPINE_ROLES
                .iter()
                .take(self.spine.len())
                .map(|role| role.name().to_string()),
        );
        roles
    }

    /// What is wrong with the table: patterns that are not normalized, one name for two bones,
    /// `*` on one side of a row only, or both sides spelled alike. Empty for a sound table.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.sides[0] == self.sides[1] {
            problems.push(format!("left and right are both `{}`", self.sides[0]));
        }
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        let mut add = |name: String, bone: String, problems: &mut Vec<String>| {
            if normalize(&name) != name || name.is_empty() {
                problems.push(format!("`{name}` is not a normalized name"));
            }
            if let Some(other) = seen.insert(name.clone(), bone.clone()) {
                problems.push(format!("`{name}` names both {other} and {bone}"));
            }
        };
        for name in self.spine {
            add((*name).to_string(), "the spine".to_string(), &mut problems);
        }
        for (role, patterns) in self.bones {
            for pattern in *patterns {
                if role.contains('*') != pattern.contains('*') {
                    problems.push(format!("{role} and `{pattern}` disagree about a side"));
                    continue;
                }
                for (role, name) in self.expand(role, pattern) {
                    add(name, role, &mut problems);
                }
            }
        }
        problems
    }

    /// The meaning of a joint name: as written first, then without the convention's prefix.
    fn meaning<'a>(&self, names: &'a BTreeMap<String, Meaning>, joint: &str) -> Option<&'a Meaning> {
        let name = normalize(joint);
        names.get(&name).or_else(|| {
            self.prefixes.iter().find_map(|prefix| {
                let rest = name.strip_prefix(prefix)?;
                let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
                names.get(rest.strip_prefix('_').unwrap_or(rest))
            })
        })
    }

    /// The roles this table gives the joints of `skeleton`. The shallowest joint wins a role two
    /// joints are named for, then the first one.
    fn assign(&self, skeleton: &Skeleton) -> BTreeMap<String, u32> {
        let names = self.names();
        let depth = depths(skeleton);
        let mut order: Vec<u32> = (0..skeleton.joint_names.len() as u32).collect();
        order.sort_by_key(|&j| (depth[j as usize], j));
        let mut roles: BTreeMap<String, u32> = BTreeMap::new();
        let mut spine = Vec::new();
        for joint in order {
            match self.meaning(&names, &skeleton.joint_names[joint as usize]) {
                Some(Meaning::Role(role)) => {
                    roles.entry(role.clone()).or_insert(joint);
                }
                Some(Meaning::Spine) => spine.push(joint),
                None => {}
            }
        }
        // The spine joints of this body only: under its hips and above its neck (or head).
        let hips = roles.get(HumanoidBone::Hips.name()).copied();
        let top = roles
            .get(HumanoidBone::Neck.name())
            .or_else(|| roles.get(HumanoidBone::Head.name()))
            .copied();
        spine.retain(|&j| {
            hips.is_none_or(|h| is_ancestor(skeleton, h, j))
                && top.is_none_or(|t| is_ancestor(skeleton, j, t))
        });
        // More spine joints than roles: the top one is the upper chest, which carries the arms.
        let count = spine.len().min(SPINE_ROLES.len());
        for (k, role) in SPINE_ROLES.iter().take(count).enumerate() {
            let joint = if k + 1 == count {
                spine[spine.len() - 1]
            } else {
                spine[k]
            };
            roles.insert(role.name().to_string(), joint);
        }
        roles
    }

    /// The score of `roles`, an assignment of this table.
    fn score_of(&self, roles: &BTreeMap<String, u32>) -> NamingScore {
        let mut score = NamingScore {
            id: self.id,
            matched: 0,
            required: 0,
        };
        for bone in HumanoidBone::ALL.into_iter().filter(|b| b.required()) {
            score.required += 1;
            score.matched += u32::from(roles.contains_key(bone.name()));
        }
        score
    }

    /// True for a joint name that carries one of the twist words.
    fn is_twist(&self, joint: &str) -> bool {
        name_tokens(joint)
            .iter()
            .any(|token| self.twist.contains(&token.as_str()))
    }
}

/// The spine roles, bottom up.
const SPINE_ROLES: [HumanoidBone; 3] = [HumanoidBone::Spine, HumanoidBone::Chest, HumanoidBone::UpperChest];

/// How well one convention fits a skeleton: the required humanoid roles its names fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamingScore {
    /// The convention.
    pub id: &'static str,
    /// Required roles the table names a joint for.
    pub matched: u32,
    /// Required roles there are.
    pub required: u32,
}

impl NamingScore {
    /// `matched / required`, 0 to 1.
    #[must_use]
    pub fn value(&self) -> f32 {
        if self.required == 0 {
            0.0
        } else {
            self.matched as f32 / self.required as f32
        }
    }

    /// True when at least half of the required roles match, the least detection accepts.
    fn fits(&self) -> bool {
        self.matched * 2 >= self.required.max(1)
    }
}

/// The conventions scored against one skeleton.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamingDetection {
    /// One score per convention, in table order.
    pub scores: Vec<NamingScore>,
    /// The index of the one best convention that fits, or `None` when none fits or several tie.
    pub best: Option<usize>,
    /// The ids that share the best score, when two or more fit equally well; empty otherwise.
    pub tied: Vec<&'static str>,
}

impl NamingDetection {
    /// The highest score reached, 0 to 1.
    #[must_use]
    pub fn top_score(&self) -> f32 {
        self.scores
            .iter()
            .max_by_key(|s| s.matched)
            .map_or(0.0, NamingScore::value)
    }
}

/// Scores `skeleton` against every convention of `table`. The best one wins when it names at least
/// half of the required humanoid roles; two that fit equally well are reported as a tie.
#[must_use]
pub fn detect_naming(skeleton: &Skeleton, table: &[BoneNaming]) -> NamingDetection {
    let scores: Vec<NamingScore> = table
        .iter()
        .map(|naming| naming.score_of(&naming.assign(skeleton)))
        .collect();
    let top = scores.iter().map(|s| s.matched).max().unwrap_or(0);
    let leaders: Vec<usize> = (0..scores.len())
        .filter(|&i| scores[i].matched == top && scores[i].fits())
        .collect();
    let (best, tied) = match leaders.as_slice() {
        [] => (None, Vec::new()),
        [one] => (Some(*one), Vec::new()),
        several => (None, several.iter().map(|&i| scores[i].id).collect()),
    };
    NamingDetection { scores, best, tied }
}

/// An id that names no convention.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("no bone naming `{id}`; use one of: {known}")]
pub struct BoneNamingError {
    /// The unknown id.
    pub id: String,
    /// The accepted ids, comma separated.
    pub known: String,
}

impl BoneNamingError {
    /// The error code of agent replies and importer messages.
    #[must_use]
    pub fn code(&self) -> &'static str {
        "bone_naming_unknown"
    }
}

/// Which convention maps a skeleton.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NamingChoice {
    /// Detect it.
    #[default]
    Auto,
    /// This one, however well it fits.
    Named(&'static BoneNaming),
}

impl NamingChoice {
    /// The choice an id of [`BONE_NAMINGS`] names; `auto` and an empty id are
    /// [`NamingChoice::Auto`].
    ///
    /// # Errors
    ///
    /// [`BoneNamingError`] for any other id.
    pub fn parse(id: &str) -> Result<Self, BoneNamingError> {
        Self::parse_in(id, BONE_NAMINGS)
    }

    /// [`Self::parse`] over another table.
    ///
    /// # Errors
    ///
    /// [`BoneNamingError`] for an id that is neither `auto` nor in `table`.
    pub fn parse_in(id: &str, table: &'static [BoneNaming]) -> Result<Self, BoneNamingError> {
        if id.is_empty() || id == BONE_NAMING_AUTO {
            return Ok(Self::Auto);
        }
        table
            .iter()
            .find(|naming| naming.id == id)
            .map(Self::Named)
            .ok_or_else(|| {
                let mut known = vec![BONE_NAMING_AUTO];
                known.extend(table.iter().map(|n| n.id));
                BoneNamingError {
                    id: id.to_string(),
                    known: known.join(", "),
                }
            })
    }

    /// The id written in settings.
    #[must_use]
    pub fn id(&self) -> &'static str {
        match self {
            Self::Auto => BONE_NAMING_AUTO,
            Self::Named(naming) => naming.id,
        }
    }
}

/// A skeleton mapped to the retarget roles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NamingMap {
    /// The convention that was used: the named one, or the detected one. `None` when detection found
    /// no fit or a tie.
    pub convention: Option<&'static str>,
    /// The score of `convention`, or the best score detection reached, 0 to 1.
    pub score: f32,
    /// The conventions that fit equally well, when detection could not choose.
    pub tied: Vec<&'static str>,
    /// Role → joint name.
    pub profile: RetargetProfile,
    /// The roles of `profile` that came from the name rules, not from the convention.
    pub guessed: Vec<String>,
    /// Twist joints, in joint order.
    pub twist: Vec<String>,
    /// Joints with no role that are not twist joints, in joint order.
    pub unmapped: Vec<String>,
}

impl NamingMap {
    /// The role of the joint named `joint`.
    #[must_use]
    pub fn role_of(&self, joint: &str) -> Option<&str> {
        self.profile
            .roles
            .iter()
            .find(|(_, j)| j.as_str() == joint)
            .map(|(role, _)| role.as_str())
    }
}

/// Maps `skeleton` to the retarget roles with a convention of [`BONE_NAMINGS`].
///
/// The convention's names come first. Roles they leave open are filled by
/// [`RetargetProfile::guess_humanoid`] with joints that have no role yet. With
/// [`NamingChoice::Auto`] and no single best convention, the whole map is that guess.
#[must_use]
pub fn map_skeleton(skeleton: &Skeleton, choice: NamingChoice) -> NamingMap {
    map_skeleton_in(skeleton, choice, BONE_NAMINGS)
}

/// [`map_skeleton`] with detection over another table.
#[must_use]
pub fn map_skeleton_in(skeleton: &Skeleton, choice: NamingChoice, table: &'static [BoneNaming]) -> NamingMap {
    let (naming, score, tied) = match choice {
        NamingChoice::Named(naming) => {
            let score = naming.score_of(&naming.assign(skeleton)).value();
            (Some(naming), score, Vec::new())
        }
        NamingChoice::Auto => {
            let detection = detect_naming(skeleton, table);
            let score = detection.top_score();
            (detection.best.and_then(|i| table.get(i)), score, detection.tied)
        }
    };
    let guess = RetargetProfile::guess_humanoid(skeleton);
    let mut guessed = Vec::new();
    let profile = match naming {
        None => {
            guessed.extend(guess.roles.keys().cloned());
            guess
        }
        Some(naming) => {
            let mut roles: BTreeMap<String, String> = naming
                .assign(skeleton)
                .into_iter()
                .map(|(role, joint)| (role, skeleton.joint_names[joint as usize].clone()))
                .collect();
            let mut used: BTreeSet<String> = roles.values().cloned().collect();
            for (role, joint) in guess.roles {
                if !roles.contains_key(&role) && used.insert(joint.clone()) {
                    guessed.push(role.clone());
                    roles.insert(role, joint);
                }
            }
            RetargetProfile { roles }
        }
    };
    let (twist, unmapped) = unmapped_joints(skeleton, &profile, naming);
    NamingMap {
        convention: naming.map(|n| n.id),
        score,
        tied,
        profile,
        guessed,
        twist,
        unmapped,
    }
}

/// The joints of `skeleton` that `profile` gives no role, in joint order: the twist joints by the
/// words of `naming` (of any shipped convention when `None`), then the others.
#[must_use]
pub fn unmapped_joints(
    skeleton: &Skeleton,
    profile: &RetargetProfile,
    naming: Option<&BoneNaming>,
) -> (Vec<String>, Vec<String>) {
    let used: BTreeSet<&str> = profile.roles.values().map(String::as_str).collect();
    skeleton
        .joint_names
        .iter()
        .filter(|name| !used.contains(name.as_str()))
        .cloned()
        .partition(|name| match naming {
            Some(naming) => naming.is_twist(name),
            None => BONE_NAMINGS.iter().any(|n| n.is_twist(name)),
        })
}
