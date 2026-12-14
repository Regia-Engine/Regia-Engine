// SPDX-License-Identifier: MPL-2.0
//! Multiplayer match saves (`docs/specs/123-match-saves.md` § 4 and § 10).
//!
//! `MatchSaveWriter` writes the binary `RMSV` container, `MatchSaveReader` validates and exposes it,
//! and [`SimSaveMigrations`] applies one-step-per-version simulation migrations to the world and
//! game-owned sections.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// The four-byte file magic.
pub const MATCH_SAVE_MAGIC: [u8; 4] = *b"RMSV";
/// The container version this build writes.
pub const MATCH_SAVE_VERSION: u16 = 1;
/// Largest accepted save file, bytes.
pub const MAX_MATCH_SAVE_BYTES: u64 = 512 << 20;
/// Largest `world` section, bytes.
pub const MAX_WORLD_SECTION_BYTES: u64 = 256 << 20;
/// Largest section other than `world`, bytes.
pub const MAX_SECTION_BYTES: u64 = 16 << 20;
/// Largest `thumbnail` section, bytes.
pub const MAX_THUMBNAIL_BYTES: u64 = 256 << 10;
/// Most sections in one file.
pub const MAX_SECTIONS: usize = 64;
/// Most seats in one save.
pub const MAX_SEAT_RECORDS: usize = 256;
/// Most stints in one seat record.
pub const MAX_STINTS_PER_SEAT: usize = 1_024;
/// Most UTF-8 bytes in a section name.
pub const MAX_SECTION_NAME_BYTES: usize = 64;
/// Most UTF-8 bytes in a label.
pub const MAX_LABEL_BYTES: usize = 64;
/// Most UTF-8 bytes in a pause-by name.
pub const MAX_PAUSE_NAME_BYTES: usize = 24;
/// Most `game:<name>` sections in one file (world and seats take the other two of the 64).
pub const MAX_GAME_SECTIONS: usize = 62;
/// Reserved section kind of the pause blob.
pub const PAUSE_SECTION_KIND: u16 = 7;

/// Flag bit: autosave.
pub const FLAG_AUTOSAVE: u16 = 1 << 0;
/// Flag bit: written by a promoted successor.
pub const FLAG_SUCCESSOR: u16 = 1 << 1;
/// Flag bit: written by a local session.
pub const FLAG_LOCAL: u16 = 1 << 2;
const KNOWN_FLAGS: u16 = FLAG_AUTOSAVE | FLAG_SUCCESSOR | FLAG_LOCAL;

const SECTION_WORLD: u16 = 1;
const SECTION_SEATS: u16 = 2;
const SECTION_RULES: u16 = 3;
const SECTION_GAME: u16 = 4;
const SECTION_THUMBNAIL: u16 = 5;
const SECTION_PENDING: u16 = 6;
/// Most role strings stored on one seat. The post-decode check and the prefix walk share it.
const MAX_ROLES_PER_SEAT: usize = 8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The BLAKE3 of a save's full bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
pub struct SaveId(pub [u8; 32]);

impl SaveId {
    /// The raw bytes.
    pub const fn bytes(self) -> [u8; 32] {
        self.0
    }
}

impl fmt::Display for SaveId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// One seat in a match save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
pub struct MatchSeat(pub u16);

/// How the saved match was running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveKind {
    /// A server-run world.
    ServerWorld,
    /// A lockstep world, with the saved input delay.
    Lockstep {
        /// The input delay in force when the save was taken.
        delay: u16,
    },
}

/// The content a save was written against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentCheck {
    /// Content-manifest hash.
    pub content_hash: [u8; 32],
    /// Level id or key.
    pub level: String,
    /// Rule-set id or key.
    pub ruleset: String,
    /// Rule-set hash.
    pub ruleset_hash: [u8; 32],
}

/// The check a loader compares after it restores the world.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StateCheck {
    /// A 32-byte digest of the loaded world.
    Digest([u8; 32]),
    /// The lockstep world hash.
    WorldHash(u64),
}

impl fmt::Display for StateCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateCheck::Digest(bytes) => {
                for byte in bytes {
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
            StateCheck::WorldHash(hash) => write!(f, "{hash:016x}"),
        }
    }
}

/// The multiplayer-pause kind stored in a save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum SavedPauseKind {
    /// The pause was direct.
    Direct = 0,
    /// The pause was granted.
    Granted = 1,
    /// The pause was voted.
    Voted = 2,
    /// The pause was administrative.
    Admin = 3,
    /// The loaded save started paused.
    Loaded = 4,
    /// The engine paused the match.
    Engine = 5,
}

/// The pause state the save captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseRecord {
    /// Why the match is paused.
    pub kind: SavedPauseKind,
    /// Which seat caused it, when any.
    pub by_seat: Option<MatchSeat>,
    /// Player-facing name of the pauser.
    pub by_name: String,
    /// The world tick the pause started at.
    pub at_world_tick: u64,
    /// Ticks spent paused so far.
    pub paused_ticks: u64,
}

/// Player-facing metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SaveMeta {
    /// UTC seconds when the file was written.
    pub written_unix_s: u64,
    /// Player-facing label.
    pub label: String,
    /// Total play time so far, in ticks.
    pub play_ticks: u64,
}

/// Seat claim policy after loading the save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClaimPolicy {
    /// Returning identities are offered their seat first.
    ReturningFirst,
    /// First claim wins.
    Open,
    /// Only the host assigns seats.
    HostAssigns,
}

/// Policy for an unclaimed seat when the next session starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EmptySeatPolicy {
    /// AI holds the seat and may hand it over later.
    AiHoldsThenHandsOver,
    /// AI keeps the seat.
    AiKeeps,
    /// The seat stays vacant.
    Vacant,
}

/// The next session's seat policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatPolicy {
    /// Claim policy.
    pub claim_policy: ClaimPolicy,
    /// Empty-seat policy.
    pub empty_seat_policy: EmptySeatPolicy,
    /// Most seats one player may hold.
    pub max_seats_per_player: u8,
}

impl Default for SeatPolicy {
    fn default() -> Self {
        Self {
            claim_policy: ClaimPolicy::ReturningFirst,
            empty_seat_policy: EmptySeatPolicy::AiHoldsThenHandsOver,
            max_seats_per_player: 1,
        }
    }
}

/// The session log the save links to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRef {
    /// The log id.
    pub log_id: [u8; 16],
    /// The first tick that log steps.
    pub first_tick: u64,
}

/// The save's place in its match chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainLink {
    /// Match id.
    pub match_id: [u8; 16],
    /// Per-match salt for identity hashes.
    pub salt: [u8; 32],
    /// Session index within the match.
    pub session_index: u32,
    /// The save this session loaded from.
    pub parent: Option<SaveId>,
    /// The session log of the writing session.
    pub log: Option<LogRef>,
    /// The source version and save when the world migrated forward.
    pub migrated_from: Option<(u32, SaveId)>,
}

/// One player's saved cross-session identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// Which account namespace this hash belongs to.
    pub kind: String,
    /// The per-match keyed hash of the account id.
    pub id_hash: [u8; 16],
}

/// Who occupies a seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Occupant {
    /// A human player.
    Human {
        /// Their stable identity.
        identity: Identity,
        /// Display name shown in the lobby.
        name: String,
    },
    /// A game AI profile.
    Ai {
        /// Profile id or name.
        profile: String,
    },
    /// Nobody occupies the seat.
    Vacant,
}

/// One occupant's stint on a seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stint {
    /// Session index.
    pub session: u32,
    /// First tick of the stint.
    pub from_tick: u64,
    /// Last tick of the stint.
    pub to_tick: u64,
    /// Who occupied the seat.
    pub occupant: Occupant,
}

/// One seat record in the `seats` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatRecord {
    /// Match seat id.
    pub seat: MatchSeat,
    /// The rules crate's `(team, slot)` id when the game uses one.
    pub rules_seat: Option<(u8, u8)>,
    /// Team id.
    pub team: u8,
    /// Game-defined role keys.
    pub roles: Vec<String>,
    /// Who held the seat when the save was taken.
    pub occupant: Occupant,
    /// Occupancy history.
    pub stints: Vec<Stint>,
    /// Whether the seat is permanently closed.
    pub closed: bool,
}

/// The postcard header stored in the container head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchSaveHeader {
    /// The game id.
    pub game_id: String,
    /// The game version string.
    pub game_version: String,
    /// Simulation tag.
    pub sim_tag: [u8; 8],
    /// Simulation version.
    pub sim_version: u32,
    /// Content the world was written against.
    pub content: ContentCheck,
    /// Engine version string.
    pub engine_version: String,
    /// Saved world kind.
    pub kind: SaveKind,
    /// Match-chain link.
    pub chain: ChainLink,
    /// The world tick saved.
    pub tick: u64,
    /// Ticks per second.
    pub tick_hz: u16,
    /// State verification value.
    pub state_check: StateCheck,
    /// Pause state, if any.
    pub paused: Option<PauseRecord>,
    /// Seat and claim policies.
    pub seat_policy: SeatPolicy,
    /// Player-facing metadata.
    pub meta: SaveMeta,
}

/// One binary section of a match save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchSaveSection {
    /// Section kind.
    pub kind: u16,
    /// Section name.
    pub name: String,
    /// Section version.
    pub version: u32,
    /// Opaque section body.
    pub body: Vec<u8>,
}

/// Container-level refusal or IO failure.
#[derive(Debug)]
pub enum MatchSaveError {
    /// The file is from a newer container version.
    NewerFormat {
        /// Version in the file.
        found: u16,
        /// Version this build reads.
        expected: u16,
    },
    /// The bytes are damaged or malformed.
    Corrupt {
        /// What was wrong.
        what: String,
        /// Optional field or section name.
        field: Option<String>,
    },
    /// One bounded field or section is over its cap.
    TooLarge {
        /// Which field or section hit the cap.
        field: String,
        /// Value found.
        len: u64,
        /// Maximum allowed.
        limit: u64,
    },
    /// The save is for another game.
    OtherGame {
        /// Game id in the save.
        saved: String,
        /// Game id of the current run.
        running: String,
    },
    /// The save is for another simulation tag.
    OtherSim {
        /// Sim tag in the save.
        saved: String,
        /// Sim tag of the current run.
        running: String,
    },
    /// The save needs a missing simulation migrator or is newer than the running sim.
    SimVersion {
        /// Sim version in the save.
        saved: u32,
        /// Sim version of the current run.
        running: u32,
        /// Game version string that wrote the save.
        game_version: String,
        /// The first missing step, when the save is older than the run.
        missing_step: Option<u32>,
    },
    /// The running content does not match the save.
    ContentMismatch {
        /// Which content field differed.
        field: &'static str,
        /// Value in the save.
        saved: String,
        /// Value of the current run.
        running: String,
    },
    /// The restored world failed its state check.
    StateMismatch {
        /// State check in the save.
        saved: String,
        /// State check of the loaded world.
        loaded: String,
    },
    /// The caller tried to load a save into an incompatible mode.
    Kind {
        /// Kind written by the save.
        saved: SaveKind,
        /// Kind the caller wants to run.
        running: SaveKind,
    },
    /// File-system IO while reading or writing the save.
    Io {
        /// Path touched.
        path: PathBuf,
        /// Underlying IO error.
        source: std::io::Error,
    },
}

impl MatchSaveError {
    /// Stable lowercase error code.
    pub const fn code(&self) -> &'static str {
        match self {
            MatchSaveError::NewerFormat { .. } => "match_save_newer_format",
            MatchSaveError::Corrupt { .. } => "match_save_corrupt",
            MatchSaveError::TooLarge { .. } => "match_save_too_large",
            MatchSaveError::OtherGame { .. } => "match_save_other_game",
            MatchSaveError::OtherSim { .. } => "match_save_other_sim",
            MatchSaveError::SimVersion { .. } => "match_save_sim_version",
            MatchSaveError::ContentMismatch { .. } => "match_save_content_mismatch",
            MatchSaveError::StateMismatch { .. } => "match_save_state_mismatch",
            MatchSaveError::Kind { .. } => "match_save_kind",
            MatchSaveError::Io { .. } => "match_save_io",
        }
    }
}

impl fmt::Display for MatchSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MatchSaveError::NewerFormat { found, expected } => {
                write!(
                    f,
                    "the save is container version {found}; this build reads version {expected}"
                )
            }
            MatchSaveError::Corrupt { what, field } => {
                if let Some(field) = field {
                    write!(f, "corrupt match save in `{field}`: {what}")
                } else {
                    write!(f, "corrupt match save: {what}")
                }
            }
            MatchSaveError::TooLarge { field, len, limit } => {
                write!(f, "field `{field}` is {len} bytes/items, over the limit {limit}")
            }
            MatchSaveError::OtherGame { saved, running } => {
                write!(
                    f,
                    "the save was written by game `{saved}`; this run is game `{running}`"
                )
            }
            MatchSaveError::OtherSim { saved, running } => {
                write!(
                    f,
                    "the save was written by sim `{saved}`; this run is sim `{running}`"
                )
            }
            MatchSaveError::SimVersion {
                saved,
                running,
                game_version,
                missing_step,
            } => {
                write!(
                    f,
                    "the save is sim version {saved} and this run is version {running} (written by game version `{game_version}`)"
                )?;
                if let Some(step) = missing_step {
                    write!(f, "; first missing step {step}")?;
                }
                Ok(())
            }
            MatchSaveError::ContentMismatch {
                field,
                saved,
                running,
            } => write!(
                f,
                "content field `{field}` differs: saved `{saved}`, running `{running}`"
            ),
            MatchSaveError::StateMismatch { saved, loaded } => {
                write!(
                    f,
                    "the loaded world state `{loaded}` does not match the save's state `{saved}`"
                )
            }
            MatchSaveError::Kind { saved, running } => {
                write!(f, "the save kind `{saved:?}` does not load into `{running:?}`")
            }
            MatchSaveError::Io { path, source } => write!(f, "{}: {}", path.display(), source),
        }
    }
}

impl std::error::Error for MatchSaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MatchSaveError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl MatchSaveError {
    fn corrupt(what: impl Into<String>) -> Self {
        Self::Corrupt {
            what: what.into(),
            field: None,
        }
    }

    fn corrupt_field(field: impl Into<String>, what: impl Into<String>) -> Self {
        Self::Corrupt {
            what: what.into(),
            field: Some(field.into()),
        }
    }
}

/// A file parsed and validated far enough to inspect its header and sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchSaveReader {
    flags: u16,
    header: MatchSaveHeader,
    sections: Vec<MatchSaveSection>,
    save_id: SaveId,
}

impl MatchSaveReader {
    /// Reads `bytes`, checking the container, the section hashes, the caps and the required sections.
    pub fn read_bytes(bytes: &[u8]) -> Result<Self, MatchSaveError> {
        if bytes.len() < 14 + 32 {
            return Err(MatchSaveError::corrupt("file too short"));
        }
        check_file_cap(bytes.len() as u64)?;
        if bytes[..4] != MATCH_SAVE_MAGIC {
            return Err(MatchSaveError::corrupt("bad magic"));
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version > MATCH_SAVE_VERSION {
            return Err(MatchSaveError::NewerFormat {
                found: version,
                expected: MATCH_SAVE_VERSION,
            });
        }
        if version == 0 {
            return Err(MatchSaveError::corrupt("version 0 is invalid"));
        }
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        if flags & !KNOWN_FLAGS != 0 {
            return Err(MatchSaveError::corrupt_field(
                "flags",
                format!("unknown flag bits {:#06x}", flags & !KNOWN_FLAGS),
            ));
        }
        let header_len = u32::from_le_bytes(
            bytes[8..12]
                .try_into()
                .map_err(|_| MatchSaveError::corrupt("bad header_len"))?,
        ) as usize;
        let mut at = 12usize;
        let header_end = at
            .checked_add(header_len)
            .ok_or_else(|| MatchSaveError::corrupt("header length overflows"))?;
        if header_end > bytes.len().saturating_sub(32) {
            return Err(MatchSaveError::corrupt("header overruns file"));
        }
        let header_bytes = &bytes[at..header_end];
        // Length prefixes (label, pause.by_name) are capped before postcard allocates them.
        // A walk that cannot stay in sync falls through; postcard still reports corruption.
        refuse_postcard_prefix(walk_match_save_header(header_bytes))?;
        let header: MatchSaveHeader = postcard::from_bytes(header_bytes)
            .map_err(|e| MatchSaveError::corrupt_field("header", e.to_string()))?;
        validate_header(&header)?;
        at = header_end;
        if at + 2 > bytes.len().saturating_sub(32) {
            return Err(MatchSaveError::corrupt("section count is truncated"));
        }
        let section_count = u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        at += 2;

        let trailer_offset = bytes.len() - 32;
        let trailer_hash = &bytes[trailer_offset..];
        let expected_trailer = blake3::hash(&bytes[..trailer_offset]);
        if trailer_hash != expected_trailer.as_bytes() {
            return Err(MatchSaveError::corrupt_field(
                "trailer",
                "trailer BLAKE3 mismatch",
            ));
        }

        if section_count > MAX_SECTIONS {
            return Err(MatchSaveError::TooLarge {
                field: "sections".to_owned(),
                len: section_count as u64,
                limit: MAX_SECTIONS as u64,
            });
        }

        let mut sections = Vec::with_capacity(section_count);
        for _ in 0..section_count {
            if at + 3 > trailer_offset {
                return Err(MatchSaveError::corrupt("section header is truncated"));
            }
            let kind = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            at += 2;
            let name_len = bytes[at] as usize;
            at += 1;
            if name_len > MAX_SECTION_NAME_BYTES {
                return Err(MatchSaveError::TooLarge {
                    field: "name".to_owned(),
                    len: name_len as u64,
                    limit: MAX_SECTION_NAME_BYTES as u64,
                });
            }
            if at + name_len > trailer_offset {
                return Err(MatchSaveError::corrupt("section name is truncated"));
            }
            let name = std::str::from_utf8(&bytes[at..at + name_len])
                .map_err(|_| MatchSaveError::corrupt("section name is not UTF-8"))?
                .to_owned();
            at += name_len;
            if at + 4 > trailer_offset {
                return Err(MatchSaveError::corrupt("section header is truncated"));
            }
            let mut version_bytes = [0u8; 4];
            version_bytes.copy_from_slice(&bytes[at..at + 4]);
            let version = u32::from_le_bytes(version_bytes);
            at += 4;
            if at + 8 > trailer_offset {
                return Err(MatchSaveError::corrupt("section header is truncated"));
            }
            let mut len_bytes = [0u8; 8];
            len_bytes.copy_from_slice(&bytes[at..at + 8]);
            let len = u64::from_le_bytes(len_bytes);
            at += 8;
            // Spec 123 § 4.2: the length word decides the cap. The hash and the body do not
            // have to be present, and the body is not copied before this check.
            let (field, limit) = section_body_limit(kind, &name);
            if len > limit {
                return Err(MatchSaveError::TooLarge { field, len, limit });
            }
            if at + 32 > trailer_offset {
                return Err(MatchSaveError::corrupt("section header is truncated"));
            }
            let hash = &bytes[at..at + 32];
            at += 32;
            let len_usize =
                usize::try_from(len).map_err(|_| MatchSaveError::corrupt("section length overflows"))?;
            let end = at
                .checked_add(len_usize)
                .ok_or_else(|| MatchSaveError::corrupt("section length overflows"))?;
            if end > trailer_offset {
                return Err(MatchSaveError::corrupt_field(
                    name.clone(),
                    "section body is truncated",
                ));
            }
            let body = bytes[at..end].to_vec();
            at = end;
            let expected = blake3::hash(&body);
            if hash != expected.as_bytes() {
                return Err(MatchSaveError::corrupt_field(
                    name.clone(),
                    "section BLAKE3 mismatch",
                ));
            }
            validate_section(kind, &name, version, &body, &header)?;
            sections.push(MatchSaveSection {
                kind,
                name,
                version,
                body,
            });
        }
        if at != trailer_offset {
            return Err(MatchSaveError::corrupt(
                "bytes remain between the last section and the trailer",
            ));
        }
        ensure_required_sections(&sections)?;
        Ok(Self {
            flags,
            header,
            sections,
            save_id: SaveId(*blake3::hash(bytes).as_bytes()),
        })
    }

    /// Reads one save file from `path`.
    ///
    /// An empty path is `match_save_io` before the file is opened.
    pub fn read(path: &Path) -> Result<Self, MatchSaveError> {
        if path.as_os_str().is_empty() {
            return Err(MatchSaveError::Io {
                path: path.to_path_buf(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "path is empty"),
            });
        }
        let meta = std::fs::metadata(path).map_err(|source| MatchSaveError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        check_file_cap(meta.len())?;
        let mut file = File::open(path).map_err(|source| MatchSaveError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|source| MatchSaveError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        Self::read_bytes(&bytes)
    }

    /// The container flags.
    pub const fn flags(&self) -> u16 {
        self.flags
    }

    /// The decoded header.
    pub fn header(&self) -> &MatchSaveHeader {
        &self.header
    }

    /// The file's full-byte hash.
    pub const fn save_id(&self) -> SaveId {
        self.save_id
    }

    /// Every section, in file order.
    pub fn sections(&self) -> &[MatchSaveSection] {
        &self.sections
    }

    /// The `world` section.
    pub fn world(&self) -> Option<&MatchSaveSection> {
        self.section(SECTION_WORLD, "world")
    }

    /// The `seats` section.
    pub fn seats(&self) -> Option<&MatchSaveSection> {
        self.section(SECTION_SEATS, "seats")
    }

    /// The decoded `seats` section.
    pub fn seat_records(&self) -> Result<Vec<SeatRecord>, MatchSaveError> {
        let section = self
            .seats()
            .ok_or_else(|| MatchSaveError::corrupt("missing seats section"))?;
        postcard::from_bytes(&section.body).map_err(|e| MatchSaveError::corrupt_field("seats", e.to_string()))
    }

    /// The `rules` section, when present.
    pub fn rules(&self) -> Option<&MatchSaveSection> {
        self.section(SECTION_RULES, "rules")
    }

    /// A named `game:<name>` section.
    pub fn game(&self, name: &str) -> Option<&MatchSaveSection> {
        self.section(SECTION_GAME, &format!("game:{name}"))
    }

    /// The `thumbnail` section, when present.
    pub fn thumbnail(&self) -> Option<&MatchSaveSection> {
        self.section(SECTION_THUMBNAIL, "thumbnail")
    }

    /// The `pending` section, when present.
    pub fn pending(&self) -> Option<&MatchSaveSection> {
        self.section(SECTION_PENDING, "pending")
    }

    /// The optional opaque `pause` section.
    pub fn pause(&self) -> Option<&MatchSaveSection> {
        self.section(PAUSE_SECTION_KIND, "pause")
    }

    /// Compare the loaded world's state check with the one in the save.
    pub fn verify_loaded_state(&self, loaded: &StateCheck) -> Result<(), MatchSaveError> {
        if &self.header.state_check == loaded {
            Ok(())
        } else {
            Err(MatchSaveError::StateMismatch {
                saved: self.header.state_check.to_string(),
                loaded: loaded.to_string(),
            })
        }
    }

    /// Evaluates and, when needed, applies sim-save migrations in place.
    ///
    /// After the registered steps, a content difference is refused unless
    /// [`VersionPolicy::allow_content_change`] is set (spec 123 § 10.4). A step that
    /// writes [`MatchSaveHeader::state_check`] keeps that value. Otherwise the saved
    /// check is replaced by the BLAKE3 of the migrated `world` section, so the
    /// pre-migration check cannot verify (spec 123 § 10.5).
    ///
    /// The migration is transactional: the steps run on a copy, and the loaded save
    /// changes only when every step and every check succeeds. On any error the header
    /// and the sections are exactly as they were read.
    pub fn migrate_for(
        &mut self,
        policy: &VersionPolicy<'_>,
        migrations: &SimSaveMigrations,
    ) -> Result<bool, MatchSaveError> {
        let verdict = evaluate_version_policy(&self.header, policy, migrations)?;
        let Some(step_count) = verdict.steps else {
            return Ok(false);
        };
        // Transactional (RF-001): every step and check runs on a copy of the header and the
        // sections. The loaded save changes only when the whole migration is accepted, so a
        // refusal (content, kind, a step error or a missing step) leaves it as it was read.
        let original_version = self.header.sim_version;
        let saved_check = self.header.state_check.clone();
        let mut header = self.header.clone();
        let mut sections = self.sections.clone();
        for from_version in original_version..policy.running_sim_version {
            let step =
                migrations
                    .get(header.sim_tag, from_version)
                    .ok_or_else(|| MatchSaveError::SimVersion {
                        saved: original_version,
                        running: policy.running_sim_version,
                        game_version: header.game_version.clone(),
                        missing_step: Some(from_version),
                    })?;
            let mut ctx = MigrateCtx {
                header: &mut header,
                sections: &mut sections,
                from_version,
                to_version: from_version + 1,
            };
            step(&mut ctx)?;
            header.sim_version = from_version + 1;
        }
        header.chain.migrated_from = Some((original_version, self.save_id));
        if header.state_check == saved_check {
            header.state_check = migrated_world_check(&saved_check, &sections);
        }
        if let Some(content) = policy.content
            && !policy.allow_content_change
        {
            compare_content(&header.content, content)?;
        }
        if let Some(kind) = policy.running_kind
            && header.kind != *kind
            && !policy.allow_kind_change
        {
            return Err(MatchSaveError::Kind {
                saved: header.kind.clone(),
                running: kind.clone(),
            });
        }
        self.header = header;
        self.sections = sections;
        Ok(step_count > 0)
    }

    /// A writer pre-filled with this save's header, flags and sections.
    pub fn to_writer(&self) -> MatchSaveWriter {
        MatchSaveWriter {
            flags: self.flags,
            header: self.header.clone(),
            sections: self.sections.clone(),
        }
    }

    fn section(&self, kind: u16, name: &str) -> Option<&MatchSaveSection> {
        self.sections
            .iter()
            .find(|section| section.kind == kind && section.name == name)
    }
}

/// A canonical or rewritten match save ready to encode or write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchSaveWriter {
    flags: u16,
    header: MatchSaveHeader,
    sections: Vec<MatchSaveSection>,
}

impl MatchSaveWriter {
    /// A new save with no sections yet.
    pub fn new(header: MatchSaveHeader) -> Self {
        Self {
            flags: 0,
            header,
            sections: Vec::new(),
        }
    }

    /// A new save with explicit container flags.
    pub fn with_flags(header: MatchSaveHeader, flags: u16) -> Result<Self, MatchSaveError> {
        if flags & !KNOWN_FLAGS != 0 {
            return Err(MatchSaveError::corrupt_field(
                "flags",
                format!("unknown flag bits {:#06x}", flags & !KNOWN_FLAGS),
            ));
        }
        Ok(Self {
            flags,
            header,
            sections: Vec::new(),
        })
    }

    /// The header that will be written.
    pub fn header(&self) -> &MatchSaveHeader {
        &self.header
    }

    /// Mutable access to the header.
    pub fn header_mut(&mut self) -> &mut MatchSaveHeader {
        &mut self.header
    }

    /// Container flags.
    pub const fn flags(&self) -> u16 {
        self.flags
    }

    /// Sets the container flags.
    pub fn set_flags(&mut self, flags: u16) -> Result<(), MatchSaveError> {
        if flags & !KNOWN_FLAGS != 0 {
            return Err(MatchSaveError::corrupt_field(
                "flags",
                format!("unknown flag bits {:#06x}", flags & !KNOWN_FLAGS),
            ));
        }
        self.flags = flags;
        Ok(())
    }

    /// Replaces or appends one section.
    pub fn set_section(
        &mut self,
        kind: u16,
        name: impl Into<String>,
        version: u32,
        body: Vec<u8>,
    ) -> Result<(), MatchSaveError> {
        let name = name.into();
        validate_section(kind, &name, version, &body, &self.header)?;
        let replacing = self
            .sections
            .iter()
            .any(|section| section.kind == kind && section.name == name);
        if kind == SECTION_GAME && !replacing {
            let games = self
                .sections
                .iter()
                .filter(|section| section.kind == SECTION_GAME)
                .count();
            if games >= MAX_GAME_SECTIONS {
                return Err(MatchSaveError::TooLarge {
                    field: "game".to_owned(),
                    len: (games as u64) + 1,
                    limit: MAX_GAME_SECTIONS as u64,
                });
            }
        }
        if let Some(section) = self
            .sections
            .iter_mut()
            .find(|section| section.kind == kind && section.name == name)
        {
            section.version = version;
            section.body = body;
        } else {
            self.sections.push(MatchSaveSection {
                kind,
                name,
                version,
                body,
            });
        }
        Ok(())
    }

    /// Sets the `world` section.
    pub fn set_world(&mut self, version: u32, body: Vec<u8>) -> Result<(), MatchSaveError> {
        self.set_section(SECTION_WORLD, "world", version, body)
    }

    /// Sets the `seats` section from records.
    pub fn set_seats(&mut self, version: u32, seats: &[SeatRecord]) -> Result<(), MatchSaveError> {
        let body =
            postcard::to_stdvec(seats).map_err(|e| MatchSaveError::corrupt_field("seats", e.to_string()))?;
        self.set_section(SECTION_SEATS, "seats", version, body)
    }

    /// Sets the raw `rules` section.
    pub fn set_rules(&mut self, version: u32, body: Vec<u8>) -> Result<(), MatchSaveError> {
        self.set_section(SECTION_RULES, "rules", version, body)
    }

    /// Sets one `game:<name>` section.
    pub fn set_game(&mut self, name: &str, version: u32, body: Vec<u8>) -> Result<(), MatchSaveError> {
        self.set_section(SECTION_GAME, format!("game:{name}"), version, body)
    }

    /// Sets the optional `thumbnail` section.
    pub fn set_thumbnail(&mut self, version: u32, body: Vec<u8>) -> Result<(), MatchSaveError> {
        self.set_section(SECTION_THUMBNAIL, "thumbnail", version, body)
    }

    /// Sets the optional `pending` section.
    pub fn set_pending(&mut self, version: u32, body: Vec<u8>) -> Result<(), MatchSaveError> {
        self.set_section(SECTION_PENDING, "pending", version, body)
    }

    /// Sets the optional opaque `pause` section.
    pub fn set_pause(&mut self, version: u32, body: Vec<u8>) -> Result<(), MatchSaveError> {
        self.set_section(PAUSE_SECTION_KIND, "pause", version, body)
    }

    /// Encodes the whole file.
    pub fn to_bytes(&self) -> Result<Vec<u8>, MatchSaveError> {
        validate_header(&self.header)?;
        if self.sections.len() > MAX_SECTIONS {
            return Err(MatchSaveError::TooLarge {
                field: "sections".to_owned(),
                len: self.sections.len() as u64,
                limit: MAX_SECTIONS as u64,
            });
        }
        let games = self
            .sections
            .iter()
            .filter(|section| section.kind == SECTION_GAME)
            .count();
        if games > MAX_GAME_SECTIONS {
            return Err(MatchSaveError::TooLarge {
                field: "game".to_owned(),
                len: games as u64,
                limit: MAX_GAME_SECTIONS as u64,
            });
        }
        ensure_required_sections(&self.sections)?;

        let header = postcard::to_stdvec(&self.header)
            .map_err(|e| MatchSaveError::corrupt_field("header", e.to_string()))?;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MATCH_SAVE_MAGIC);
        bytes.extend_from_slice(&MATCH_SAVE_VERSION.to_le_bytes());
        bytes.extend_from_slice(&self.flags.to_le_bytes());
        bytes.extend_from_slice(&(header.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&(self.sections.len() as u16).to_le_bytes());
        for section in &self.sections {
            validate_section(
                section.kind,
                &section.name,
                section.version,
                &section.body,
                &self.header,
            )?;
            bytes.extend_from_slice(&section.kind.to_le_bytes());
            bytes.push(section.name.len() as u8);
            bytes.extend_from_slice(section.name.as_bytes());
            bytes.extend_from_slice(&section.version.to_le_bytes());
            bytes.extend_from_slice(&(section.body.len() as u64).to_le_bytes());
            bytes.extend_from_slice(blake3::hash(&section.body).as_bytes());
            bytes.extend_from_slice(&section.body);
        }
        check_file_cap((bytes.len() as u64).saturating_add(32))?;
        let trailer = blake3::hash(&bytes);
        bytes.extend_from_slice(trailer.as_bytes());
        Ok(bytes)
    }

    /// Writes the save atomically to `path`.
    pub fn write_atomic(&self, path: &Path) -> Result<SaveId, MatchSaveError> {
        let bytes = self.to_bytes()?;
        write_atomic(path, &bytes)?;
        Ok(SaveId(*blake3::hash(&bytes).as_bytes()))
    }
}

/// What the caller expects to load this save into.
#[derive(Debug, Clone)]
pub struct VersionPolicy<'a> {
    /// The current game id.
    pub running_game_id: &'a str,
    /// The current simulation tag.
    pub running_sim_tag: [u8; 8],
    /// The current simulation version.
    pub running_sim_version: u32,
    /// The current content, when known.
    pub content: Option<&'a ContentCheck>,
    /// The target run kind, when known.
    pub running_kind: Option<&'a SaveKind>,
    /// Whether the game explicitly accepts a kind change.
    pub allow_kind_change: bool,
    /// Whether the game explicitly accepts a content change.
    pub allow_content_change: bool,
}

/// The pure outcome of version-policy evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionPolicyVerdict {
    /// `Some(n)` when the save must apply `n` migration steps before it loads.
    pub steps: Option<u32>,
}

/// One registered migration step.
pub type SimMigrationFn = fn(&mut MigrateCtx<'_>) -> Result<(), MatchSaveError>;

/// Registered sim-save migrators keyed by `(tag, from_version)`.
#[derive(Debug, Clone, Default)]
pub struct SimSaveMigrations {
    steps: BTreeMap<([u8; 8], u32), SimMigrationFn>,
}

impl SimSaveMigrations {
    /// Registers the step from `from_version` to `from_version + 1` for `tag`.
    pub fn register(&mut self, tag: [u8; 8], from_version: u32, step: SimMigrationFn) {
        self.steps.insert((tag, from_version), step);
    }

    /// The step for `tag` from `from_version`, when present.
    pub fn get(&self, tag: [u8; 8], from_version: u32) -> Option<SimMigrationFn> {
        self.steps.get(&(tag, from_version)).copied()
    }
}

/// Section bytes a migration step may rewrite.
pub struct MigrateCtx<'a> {
    header: &'a mut MatchSaveHeader,
    sections: &'a mut Vec<MatchSaveSection>,
    /// Version the step migrates from.
    pub from_version: u32,
    /// Version the step migrates to.
    pub to_version: u32,
}

impl<'a> MigrateCtx<'a> {
    /// The header being migrated.
    pub fn header(&self) -> &MatchSaveHeader {
        self.header
    }

    /// Mutable access to the header.
    pub fn header_mut(&mut self) -> &mut MatchSaveHeader {
        self.header
    }

    /// The `world` bytes.
    pub fn world(&self) -> Option<&[u8]> {
        self.section("world").map(|section| section.body.as_slice())
    }

    /// Mutable access to the `world` bytes.
    pub fn world_mut(&mut self) -> Option<&mut Vec<u8>> {
        self.section_mut("world").map(|section| &mut section.body)
    }

    /// A section by its full name.
    pub fn section(&self, name: &str) -> Option<&MatchSaveSection> {
        self.sections.iter().find(|section| section.name == name)
    }

    /// Mutable access to a section by its full name.
    pub fn section_mut(&mut self, name: &str) -> Option<&mut MatchSaveSection> {
        self.sections.iter_mut().find(|section| section.name == name)
    }
}

/// Evaluates the version policy without mutating the save.
pub fn evaluate_version_policy(
    header: &MatchSaveHeader,
    policy: &VersionPolicy<'_>,
    migrations: &SimSaveMigrations,
) -> Result<VersionPolicyVerdict, MatchSaveError> {
    if header.game_id != policy.running_game_id {
        return Err(MatchSaveError::OtherGame {
            saved: header.game_id.clone(),
            running: policy.running_game_id.to_owned(),
        });
    }
    if header.sim_tag != policy.running_sim_tag {
        return Err(MatchSaveError::OtherSim {
            saved: printable_tag(&header.sim_tag),
            running: printable_tag(&policy.running_sim_tag),
        });
    }
    if let Some(kind) = policy.running_kind
        && header.kind != *kind
        && !policy.allow_kind_change
    {
        return Err(MatchSaveError::Kind {
            saved: header.kind.clone(),
            running: kind.clone(),
        });
    }
    if header.sim_version > policy.running_sim_version {
        return Err(MatchSaveError::SimVersion {
            saved: header.sim_version,
            running: policy.running_sim_version,
            game_version: header.game_version.clone(),
            missing_step: None,
        });
    }
    if header.sim_version < policy.running_sim_version {
        for step in header.sim_version..policy.running_sim_version {
            if migrations.get(header.sim_tag, step).is_none() {
                return Err(MatchSaveError::SimVersion {
                    saved: header.sim_version,
                    running: policy.running_sim_version,
                    game_version: header.game_version.clone(),
                    missing_step: Some(step),
                });
            }
        }
        return Ok(VersionPolicyVerdict {
            steps: Some(policy.running_sim_version - header.sim_version),
        });
    }
    if let Some(content) = policy.content
        && !policy.allow_content_change
    {
        compare_content(&header.content, content)?;
    }
    Ok(VersionPolicyVerdict { steps: None })
}

/// Writes `bytes` to `path` through a per-call temp file and a rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), MatchSaveError> {
    let dir = path
        .parent()
        .ok_or_else(|| MatchSaveError::corrupt("path has no parent directory"))?;
    std::fs::create_dir_all(dir).map_err(|source| MatchSaveError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let temp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    // The file closes at the end of this block, before the rename (a block, not `drop`: `File`
    // has no `Drop` impl on wasm32, where clippy's `drop_non_drop` fires).
    {
        let mut file = File::create(&temp).map_err(|source| MatchSaveError::Io {
            path: temp.clone(),
            source,
        })?;
        if let Err(source) = file.write_all(bytes) {
            let _ = std::fs::remove_file(&temp);
            return Err(MatchSaveError::Io { path: temp, source });
        }
        if let Err(source) = file.sync_all() {
            let _ = std::fs::remove_file(&temp);
            return Err(MatchSaveError::Io { path: temp, source });
        }
    }
    if let Err(source) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(MatchSaveError::Io { path: temp, source });
    }
    if let Ok(dir_file) = File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

enum PrefixFail {
    Stop,
    TooLarge { field: String, len: u64, limit: u64 },
}

fn refuse_postcard_prefix(walked: Result<(), PrefixFail>) -> Result<(), MatchSaveError> {
    match walked {
        Ok(()) | Err(PrefixFail::Stop) => Ok(()),
        Err(PrefixFail::TooLarge { field, len, limit }) => {
            Err(MatchSaveError::TooLarge { field, len, limit })
        }
    }
}

/// Cursor over a postcard buffer. It never allocates the strings or sequences it measures.
struct PostcardCursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> PostcardCursor<'a> {
    fn take_u8(&mut self) -> Result<u8, PrefixFail> {
        let byte = *self.bytes.get(self.at).ok_or(PrefixFail::Stop)?;
        self.at += 1;
        Ok(byte)
    }

    fn take_raw(&mut self, len: usize) -> Result<(), PrefixFail> {
        let end = self.at.checked_add(len).ok_or(PrefixFail::Stop)?;
        if end > self.bytes.len() {
            return Err(PrefixFail::Stop);
        }
        self.at = end;
        Ok(())
    }

    /// Postcard's unsigned LEB128. The tenth byte may only be 0 or 1, matching `u64`.
    fn take_varint_u64(&mut self) -> Result<u64, PrefixFail> {
        let mut out = 0u64;
        for i in 0..9 {
            let val = self.take_u8()?;
            out |= u64::from(val & 0x7f) << (7 * i);
            if val & 0x80 == 0 {
                return Ok(out);
            }
        }
        let last = self.take_u8()?;
        if last > 1 {
            return Err(PrefixFail::Stop);
        }
        Ok(out | (u64::from(last) << 63))
    }

    fn take_varint_max(&mut self, max_inclusive: u64) -> Result<u64, PrefixFail> {
        let value = self.take_varint_u64()?;
        if value > max_inclusive {
            Err(PrefixFail::Stop)
        } else {
            Ok(value)
        }
    }

    fn take_bool(&mut self) -> Result<(), PrefixFail> {
        match self.take_u8()? {
            0 | 1 => Ok(()),
            _ => Err(PrefixFail::Stop),
        }
    }

    fn take_some(&mut self) -> Result<bool, PrefixFail> {
        match self.take_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(PrefixFail::Stop),
        }
    }

    fn skip_string(&mut self) -> Result<(), PrefixFail> {
        let len = self.take_varint_u64()?;
        let len = usize::try_from(len).map_err(|_| PrefixFail::Stop)?;
        self.take_raw(len)
    }

    /// Cap a string from its length prefix. The bytes do not have to follow the prefix.
    fn capped_string(&mut self, field: &str, limit: u64) -> Result<(), PrefixFail> {
        let len = self.take_varint_u64()?;
        if len > limit {
            return Err(PrefixFail::TooLarge {
                field: field.to_owned(),
                len,
                limit,
            });
        }
        let len = usize::try_from(len).map_err(|_| PrefixFail::Stop)?;
        self.take_raw(len)
    }

    /// Cap a sequence from its length prefix, before any element is visited.
    fn capped_count(&mut self, field: String, limit: u64) -> Result<u64, PrefixFail> {
        let len = self.take_varint_u64()?;
        if len > limit {
            Err(PrefixFail::TooLarge { field, len, limit })
        } else {
            Ok(len)
        }
    }
}

fn walk_match_save_header(bytes: &[u8]) -> Result<(), PrefixFail> {
    let mut cursor = PostcardCursor { bytes, at: 0 };
    cursor.skip_string()?;
    cursor.skip_string()?;
    cursor.take_raw(8)?;
    cursor.take_varint_max(u64::from(u32::MAX))?;
    cursor.take_raw(32)?;
    cursor.skip_string()?;
    cursor.skip_string()?;
    cursor.take_raw(32)?;
    cursor.skip_string()?;
    walk_save_kind(&mut cursor)?;
    walk_chain(&mut cursor)?;
    cursor.take_varint_u64()?;
    cursor.take_varint_max(u64::from(u16::MAX))?;
    walk_state_check(&mut cursor)?;
    if cursor.take_some()? {
        walk_pause(&mut cursor)?;
    }
    walk_seat_policy(&mut cursor)?;
    walk_meta(&mut cursor)
}

fn walk_save_kind(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    let kind = cursor.take_varint_max(1)?;
    if kind == 1 {
        cursor.take_varint_max(u64::from(u16::MAX))?;
    }
    Ok(())
}

fn walk_chain(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    cursor.take_raw(16)?;
    cursor.take_raw(32)?;
    cursor.take_varint_max(u64::from(u32::MAX))?;
    if cursor.take_some()? {
        cursor.take_raw(32)?;
    }
    if cursor.take_some()? {
        cursor.take_raw(16)?;
        cursor.take_varint_u64()?;
    }
    if cursor.take_some()? {
        cursor.take_varint_max(u64::from(u32::MAX))?;
        cursor.take_raw(32)?;
    }
    Ok(())
}

fn walk_state_check(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    let kind = cursor.take_varint_max(1)?;
    if kind == 0 {
        cursor.take_raw(32)
    } else {
        cursor.take_varint_u64().map(|_| ())
    }
}

fn walk_pause(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    cursor.take_varint_max(5)?;
    if cursor.take_some()? {
        cursor.take_varint_max(u64::from(u16::MAX))?;
    }
    cursor.capped_string("pause.by_name", MAX_PAUSE_NAME_BYTES as u64)?;
    cursor.take_varint_u64()?;
    cursor.take_varint_u64().map(|_| ())
}

fn walk_seat_policy(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    cursor.take_varint_max(2)?;
    cursor.take_varint_max(2)?;
    cursor.take_u8().map(|_| ())
}

fn walk_meta(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    cursor.take_varint_u64()?;
    cursor.capped_string("label", MAX_LABEL_BYTES as u64)?;
    cursor.take_varint_u64().map(|_| ())
}

fn walk_seats_body(body: &[u8]) -> Result<(), PrefixFail> {
    let mut cursor = PostcardCursor { bytes: body, at: 0 };
    let count = cursor.capped_count("seats".to_owned(), MAX_SEAT_RECORDS as u64)?;
    for _ in 0..count {
        walk_seat_record(&mut cursor)?;
    }
    Ok(())
}

fn walk_seat_record(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    let seat = cursor.take_varint_max(u64::from(u16::MAX))?;
    if cursor.take_some()? {
        cursor.take_u8()?;
        cursor.take_u8()?;
    }
    cursor.take_u8()?;
    let roles = cursor.capped_count(format!("seat {seat} roles"), MAX_ROLES_PER_SEAT as u64)?;
    for _ in 0..roles {
        cursor.capped_string(&format!("seat {seat} role"), MAX_SECTION_NAME_BYTES as u64)?;
    }
    walk_occupant(cursor)?;
    let stints = cursor.capped_count(format!("seat {seat} stints"), MAX_STINTS_PER_SEAT as u64)?;
    for _ in 0..stints {
        walk_stint(cursor)?;
    }
    cursor.take_bool()
}

fn walk_stint(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    cursor.take_varint_max(u64::from(u32::MAX))?;
    cursor.take_varint_u64()?;
    cursor.take_varint_u64()?;
    walk_occupant(cursor)
}

fn walk_occupant(cursor: &mut PostcardCursor<'_>) -> Result<(), PrefixFail> {
    match cursor.take_varint_max(2)? {
        0 => {
            cursor.skip_string()?;
            cursor.take_raw(16)?;
            cursor.skip_string()
        }
        1 => cursor.skip_string(),
        _ => Ok(()),
    }
}

fn validate_header(header: &MatchSaveHeader) -> Result<(), MatchSaveError> {
    if header.tick_hz == 0 {
        return Err(MatchSaveError::corrupt_field(
            "tick_hz",
            "tick_hz must be non-zero",
        ));
    }
    if header.meta.label.len() > MAX_LABEL_BYTES {
        return Err(MatchSaveError::TooLarge {
            field: "label".to_owned(),
            len: header.meta.label.len() as u64,
            limit: MAX_LABEL_BYTES as u64,
        });
    }
    if let Some(paused) = &header.paused
        && paused.by_name.len() > MAX_PAUSE_NAME_BYTES
    {
        return Err(MatchSaveError::TooLarge {
            field: "pause.by_name".to_owned(),
            len: paused.by_name.len() as u64,
            limit: MAX_PAUSE_NAME_BYTES as u64,
        });
    }
    Ok(())
}

/// Cap for one section body. `world` and `thumbnail` have their own limits; every other
/// section uses [`MAX_SECTION_BYTES`] and is named by its section name.
fn section_body_limit(kind: u16, name: &str) -> (String, u64) {
    if kind == SECTION_WORLD {
        ("world".to_owned(), MAX_WORLD_SECTION_BYTES)
    } else if kind == SECTION_THUMBNAIL {
        ("thumbnail".to_owned(), MAX_THUMBNAIL_BYTES)
    } else {
        (name.to_owned(), MAX_SECTION_BYTES)
    }
}

fn validate_section(
    kind: u16,
    name: &str,
    _version: u32,
    body: &[u8],
    header: &MatchSaveHeader,
) -> Result<(), MatchSaveError> {
    if name.len() > MAX_SECTION_NAME_BYTES {
        return Err(MatchSaveError::TooLarge {
            field: "name".to_owned(),
            len: name.len() as u64,
            limit: MAX_SECTION_NAME_BYTES as u64,
        });
    }
    let (field, limit) = section_body_limit(kind, name);
    if body.len() as u64 > limit {
        return Err(MatchSaveError::TooLarge {
            field,
            len: body.len() as u64,
            limit,
        });
    }
    match kind {
        SECTION_WORLD if name != "world" => {
            Err(MatchSaveError::corrupt_field(name, "kind 1 must be `world`"))
        }
        SECTION_SEATS if name != "seats" => {
            Err(MatchSaveError::corrupt_field(name, "kind 2 must be `seats`"))
        }
        SECTION_RULES if name != "rules" => {
            Err(MatchSaveError::corrupt_field(name, "kind 3 must be `rules`"))
        }
        SECTION_GAME if !name.starts_with("game:") => Err(MatchSaveError::corrupt_field(
            name,
            "kind 4 names must start `game:`",
        )),
        SECTION_THUMBNAIL if name != "thumbnail" => {
            Err(MatchSaveError::corrupt_field(name, "kind 5 must be `thumbnail`"))
        }
        SECTION_PENDING if name != "pending" => {
            Err(MatchSaveError::corrupt_field(name, "kind 6 must be `pending`"))
        }
        PAUSE_SECTION_KIND if name != "pause" => {
            Err(MatchSaveError::corrupt_field(name, "kind 7 must be `pause`"))
        }
        SECTION_SEATS => validate_seats_section(body, header),
        _ => Ok(()),
    }
}

fn validate_seats_section(body: &[u8], header: &MatchSaveHeader) -> Result<(), MatchSaveError> {
    // Seat, stint and role counts are capped from their length prefixes, before postcard
    // builds the `Vec` (a short buffer with an over-cap prefix is `match_save_too_large`).
    refuse_postcard_prefix(walk_seats_body(body))?;
    let seats: Vec<SeatRecord> =
        postcard::from_bytes(body).map_err(|e| MatchSaveError::corrupt_field("seats", e.to_string()))?;
    if seats.len() > MAX_SEAT_RECORDS {
        return Err(MatchSaveError::TooLarge {
            field: "seats".to_owned(),
            len: seats.len() as u64,
            limit: MAX_SEAT_RECORDS as u64,
        });
    }
    let mut previous: Option<u16> = None;
    for seat in &seats {
        if let Some(earlier) = previous
            && seat.seat.0 <= earlier
        {
            return Err(MatchSaveError::corrupt_field(
                "seats",
                format!("seat {} is not strictly after {earlier}", seat.seat.0),
            ));
        }
        previous = Some(seat.seat.0);
        if seat.roles.len() > MAX_ROLES_PER_SEAT {
            return Err(MatchSaveError::TooLarge {
                field: format!("seat {} roles", seat.seat.0),
                len: seat.roles.len() as u64,
                limit: MAX_ROLES_PER_SEAT as u64,
            });
        }
        if seat.stints.len() > MAX_STINTS_PER_SEAT {
            return Err(MatchSaveError::TooLarge {
                field: format!("seat {} stints", seat.seat.0),
                len: seat.stints.len() as u64,
                limit: MAX_STINTS_PER_SEAT as u64,
            });
        }
        for role in &seat.roles {
            if role.len() > MAX_SECTION_NAME_BYTES {
                return Err(MatchSaveError::TooLarge {
                    field: format!("seat {} role", seat.seat.0),
                    len: role.len() as u64,
                    limit: MAX_SECTION_NAME_BYTES as u64,
                });
            }
        }
    }
    if matches!(header.kind, SaveKind::Lockstep { .. }) && header.state_check == StateCheck::Digest([0; 32]) {
        return Err(MatchSaveError::corrupt_field(
            "state_check",
            "lockstep saves use WorldHash, not a zero digest",
        ));
    }
    Ok(())
}

fn ensure_required_sections(sections: &[MatchSaveSection]) -> Result<(), MatchSaveError> {
    let need = [(SECTION_WORLD, "world"), (SECTION_SEATS, "seats")];
    for (kind, name) in need {
        if !sections
            .iter()
            .any(|section| section.kind == kind && section.name == name)
        {
            return Err(MatchSaveError::corrupt(format!(
                "missing required section `{name}`"
            )));
        }
    }
    Ok(())
}

/// The check that replaces a pre-migration `state_check` (spec 123 § 10.5).
///
/// The migrated world's own check is the BLAKE3 of the `world` section, in the same
/// variant the save already used. When that digest collides with the saved check, one
/// byte is flipped so the pre-migration value cannot verify.
fn migrated_world_check(saved: &StateCheck, sections: &[MatchSaveSection]) -> StateCheck {
    let world = sections
        .iter()
        .find(|section| section.kind == SECTION_WORLD && section.name == "world")
        .map(|section| section.body.as_slice())
        .unwrap_or(b"");
    let digest = *blake3::hash(world).as_bytes();
    let next = match saved {
        StateCheck::Digest(_) => StateCheck::Digest(digest),
        StateCheck::WorldHash(_) => {
            let mut le = [0u8; 8];
            le.copy_from_slice(&digest[..8]);
            StateCheck::WorldHash(u64::from_le_bytes(le))
        }
    };
    if &next != saved {
        return next;
    }
    match next {
        StateCheck::Digest(mut bytes) => {
            bytes[31] ^= 0xff;
            StateCheck::Digest(bytes)
        }
        StateCheck::WorldHash(hash) => StateCheck::WorldHash(hash ^ 1),
    }
}

fn compare_content(saved: &ContentCheck, running: &ContentCheck) -> Result<(), MatchSaveError> {
    if saved.content_hash != running.content_hash {
        return Err(MatchSaveError::ContentMismatch {
            field: "content_hash",
            saved: hex32(&saved.content_hash),
            running: hex32(&running.content_hash),
        });
    }
    if saved.level != running.level {
        return Err(MatchSaveError::ContentMismatch {
            field: "level",
            saved: saved.level.clone(),
            running: running.level.clone(),
        });
    }
    if saved.ruleset != running.ruleset {
        return Err(MatchSaveError::ContentMismatch {
            field: "ruleset",
            saved: saved.ruleset.clone(),
            running: running.ruleset.clone(),
        });
    }
    if saved.ruleset_hash != running.ruleset_hash {
        return Err(MatchSaveError::ContentMismatch {
            field: "ruleset_hash",
            saved: hex32(&saved.ruleset_hash),
            running: hex32(&running.ruleset_hash),
        });
    }
    Ok(())
}

fn printable_tag(tag: &[u8; 8]) -> String {
    let mut out = String::new();
    for &byte in tag {
        if byte.is_ascii_graphic() {
            out.push(char::from(byte));
        } else if byte != 0 {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

/// Refuses a file whose length is over [`MAX_MATCH_SAVE_BYTES`].
///
/// Callers pass the length they already know, so a cap check does not allocate the file.
pub fn check_file_cap(len: u64) -> Result<(), MatchSaveError> {
    if len > MAX_MATCH_SAVE_BYTES {
        Err(MatchSaveError::TooLarge {
            field: "file".to_owned(),
            len,
            limit: MAX_MATCH_SAVE_BYTES,
        })
    } else {
        Ok(())
    }
}

/// Schema fingerprint of the match-save container and the rules section it carries.
///
/// `cargo xtask check-formats` hashes this string. The rules-state list is included here so the
/// format gate sees a `MatchSession` field change without a dependency from `regia_rules` back
/// onto this crate.
#[must_use]
pub fn match_save_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    let shape = join_field_lists(&[
        serde_field_names::<MatchSaveHeader>(),
        serde_field_names::<ContentCheck>(),
        serde_variant_names::<SaveKind>(),
        serde_variant_shapes::<SaveKind>(),
        serde_variant_names::<StateCheck>(),
        serde_variant_shapes::<StateCheck>(),
        serde_field_names::<PauseRecord>(),
        serde_variant_names::<SavedPauseKind>(),
        serde_variant_shapes::<SavedPauseKind>(),
        serde_field_names::<SaveMeta>(),
        serde_field_names::<SeatPolicy>(),
        serde_variant_names::<ClaimPolicy>(),
        serde_variant_shapes::<ClaimPolicy>(),
        serde_variant_names::<EmptySeatPolicy>(),
        serde_variant_shapes::<EmptySeatPolicy>(),
        serde_field_names::<ChainLink>(),
        serde_field_names::<LogRef>(),
        serde_field_names::<SeatRecord>(),
        serde_variant_names::<Occupant>(),
        serde_variant_shapes::<Occupant>(),
        serde_field_names::<Identity>(),
        serde_field_names::<Stint>(),
    ]);
    format!(
        "RMSV v{MATCH_SAVE_VERSION}\nsections: world,seats,rules,game,thumbnail,pending,pause\ncaps: file={MAX_MATCH_SAVE_BYTES} world={MAX_WORLD_SECTION_BYTES} section={MAX_SECTION_BYTES} thumbnail={MAX_THUMBNAIL_BYTES} sections={MAX_SECTIONS} game={MAX_GAME_SECTIONS} seats={MAX_SEAT_RECORDS} stints={MAX_STINTS_PER_SEAT} name={MAX_SECTION_NAME_BYTES} label={MAX_LABEL_BYTES} pause_name={MAX_PAUSE_NAME_BYTES}\n{shape}\nrules:\n{}",
        regia_rules::save_state::rules_state_schema_fingerprint()
    )
}

fn hex32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section_body_ranges(bytes: &[u8]) -> Vec<(String, std::ops::Range<usize>)> {
        let header_len = u32::from_le_bytes(bytes[8..12].try_into().expect("header len")) as usize;
        let mut at = 12 + header_len;
        let count = u16::from_le_bytes(bytes[at..at + 2].try_into().expect("count")) as usize;
        at += 2;
        let trailer = bytes.len() - 32;
        let mut ranges = Vec::new();
        for _ in 0..count {
            at += 2;
            let name_len = bytes[at] as usize;
            at += 1;
            let name = std::str::from_utf8(&bytes[at..at + name_len])
                .expect("utf8 name")
                .to_owned();
            at += name_len;
            at += 4;
            let len = u64::from_le_bytes(bytes[at..at + 8].try_into().expect("len")) as usize;
            at += 8;
            at += 32;
            let start = at;
            let end = at + len;
            assert!(end <= trailer, "section overruns trailer");
            ranges.push((name, start..end));
            at = end;
        }
        ranges
    }

    fn base_header() -> MatchSaveHeader {
        MatchSaveHeader {
            game_id: "regia.test".to_owned(),
            game_version: "0.8.0-test".to_owned(),
            sim_tag: *b"SIMTEST\0",
            sim_version: 3,
            content: ContentCheck {
                content_hash: [0x11; 32],
                level: "arena".to_owned(),
                ruleset: "skirmish".to_owned(),
                ruleset_hash: [0x22; 32],
            },
            engine_version: "0.8.0".to_owned(),
            kind: SaveKind::ServerWorld,
            chain: ChainLink {
                match_id: [0x33; 16],
                salt: [0x44; 32],
                session_index: 1,
                parent: None,
                log: Some(LogRef {
                    log_id: [0x55; 16],
                    first_tick: 100,
                }),
                migrated_from: None,
            },
            tick: 123,
            tick_hz: 30,
            state_check: StateCheck::Digest([0x66; 32]),
            paused: Some(PauseRecord {
                kind: SavedPauseKind::Loaded,
                by_seat: Some(MatchSeat(1)),
                by_name: "Host".to_owned(),
                at_world_tick: 120,
                paused_ticks: 3,
            }),
            seat_policy: SeatPolicy::default(),
            meta: SaveMeta {
                written_unix_s: 1_763_784_000,
                label: "checkpoint".to_owned(),
                play_ticks: 3_600,
            },
        }
    }

    fn sample_seats() -> Vec<SeatRecord> {
        vec![
            SeatRecord {
                seat: MatchSeat(0),
                rules_seat: Some((1, 0)),
                team: 1,
                roles: vec!["commander".to_owned()],
                occupant: Occupant::Human {
                    identity: Identity {
                        kind: "profile".to_owned(),
                        id_hash: [0x77; 16],
                    },
                    name: "Ada".to_owned(),
                },
                stints: vec![Stint {
                    session: 1,
                    from_tick: 0,
                    to_tick: 123,
                    occupant: Occupant::Human {
                        identity: Identity {
                            kind: "profile".to_owned(),
                            id_hash: [0x77; 16],
                        },
                        name: "Ada".to_owned(),
                    },
                }],
                closed: false,
            },
            SeatRecord {
                seat: MatchSeat(1),
                rules_seat: Some((1, 1)),
                team: 1,
                roles: vec!["wing".to_owned()],
                occupant: Occupant::Ai {
                    profile: "default".to_owned(),
                },
                stints: vec![Stint {
                    session: 1,
                    from_tick: 0,
                    to_tick: 123,
                    occupant: Occupant::Ai {
                        profile: "default".to_owned(),
                    },
                }],
                closed: false,
            },
        ]
    }

    fn sample_save() -> MatchSaveWriter {
        let mut writer =
            MatchSaveWriter::with_flags(base_header(), FLAG_AUTOSAVE | FLAG_LOCAL).expect("flags");
        writer.set_world(1, b"world-bytes".to_vec()).expect("world");
        writer.set_seats(1, &sample_seats()).expect("seats");
        writer.set_rules(1, b"rules-state".to_vec()).expect("rules");
        writer.set_game("roles", 2, b"roles-body".to_vec()).expect("game");
        writer.set_thumbnail(1, b"png".to_vec()).expect("thumb");
        writer.set_pending(1, b"pending".to_vec()).expect("pending");
        writer.set_pause(1, b"opaque-pause".to_vec()).expect("pause");
        writer
    }

    #[test]
    fn write_then_read_back_equal_and_rewrite_is_identical() {
        let writer = sample_save();
        let bytes = writer.to_bytes().expect("encode");
        let reader = MatchSaveReader::read_bytes(&bytes).expect("read");
        assert_eq!(reader.flags(), FLAG_AUTOSAVE | FLAG_LOCAL);
        assert_eq!(reader.header(), writer.header());
        assert_eq!(reader.world().expect("world").body, b"world-bytes");
        assert_eq!(reader.pause().expect("pause").body, b"opaque-pause");
        assert_eq!(reader.seat_records().expect("seats"), sample_seats());
        let rewritten = reader.to_writer().to_bytes().expect("rewrite");
        assert_eq!(rewritten, bytes);
    }

    #[test]
    fn corruption_of_each_section_and_the_trailer_is_named() {
        let writer = sample_save();
        let bytes = writer.to_bytes().expect("encode");
        for (section, range) in section_body_ranges(&bytes) {
            let mut broken = bytes.clone();
            broken[range.start] ^= 1;
            let trailer_at = broken.len() - 32;
            let trailer = blake3::hash(&broken[..trailer_at]);
            broken[trailer_at..].copy_from_slice(trailer.as_bytes());
            let error = MatchSaveReader::read_bytes(&broken).expect_err("corrupt section is refused");
            assert_eq!(error.code(), "match_save_corrupt");
            assert!(error.to_string().contains(&section), "{error}");
        }
        let mut broken = bytes.clone();
        let last = broken.len() - 1;
        broken[last] ^= 1;
        let error = MatchSaveReader::read_bytes(&broken).expect_err("corrupt trailer is refused");
        assert_eq!(error.code(), "match_save_corrupt");
        assert!(error.to_string().contains("trailer"), "{error}");
    }

    #[test]
    fn caps_are_refused_with_the_field_name() {
        let mut writer = sample_save();
        writer.header_mut().meta.label = "x".repeat(MAX_LABEL_BYTES + 1);
        let error = writer.to_bytes().expect_err("label over cap");
        assert_eq!(error.code(), "match_save_too_large");
        assert!(error.to_string().contains("label"), "{error}");

        let mut writer = sample_save();
        let error = writer
            .set_world(1, vec![0; MAX_WORLD_SECTION_BYTES as usize + 1])
            .expect_err("world over cap");
        assert_eq!(error.code(), "match_save_too_large");
        assert!(error.to_string().contains("world"), "{error}");

        let mut seats = sample_seats();
        while seats.len() <= MAX_SEAT_RECORDS {
            seats.push(sample_seats()[0].clone());
        }
        let mut writer = sample_save();
        let error = writer.set_seats(1, &seats).expect_err("too many seats");
        assert_eq!(error.code(), "match_save_too_large");
        assert!(error.to_string().contains("seats"), "{error}");
    }

    #[test]
    fn container_version_plus_one_is_refused_with_both_versions() {
        let writer = sample_save();
        let mut bytes = writer.to_bytes().expect("encode");
        bytes[4..6].copy_from_slice(&(MATCH_SAVE_VERSION + 1).to_le_bytes());
        let error = MatchSaveReader::read_bytes(&bytes).expect_err("newer container");
        assert_eq!(error.code(), "match_save_newer_format");
        let text = error.to_string();
        assert!(text.contains(&(MATCH_SAVE_VERSION + 1).to_string()), "{text}");
        assert!(text.contains(&MATCH_SAVE_VERSION.to_string()), "{text}");
    }

    #[test]
    fn version_policy_accepts_one_registered_step_and_refuses_the_missing_one() {
        let mut reader =
            MatchSaveReader::read_bytes(&sample_save().to_bytes().expect("encode")).expect("read");
        reader.header.sim_version = 2;
        let content = base_header().content;
        let policy = VersionPolicy {
            running_game_id: "regia.test",
            running_sim_tag: *b"SIMTEST\0",
            running_sim_version: 3,
            content: Some(&content),
            running_kind: Some(&SaveKind::ServerWorld),
            allow_kind_change: false,
            allow_content_change: false,
        };
        let error = reader
            .clone()
            .migrate_for(&policy, &SimSaveMigrations::default())
            .expect_err("missing step is refused");
        assert_eq!(error.code(), "match_save_sim_version");
        let text = error.to_string();
        assert!(text.contains("first missing step"), "{text}");
        assert!(text.contains('2'), "{text}");
        assert!(text.contains('3'), "{text}");

        let mut migrations = SimSaveMigrations::default();
        migrations.register(*b"SIMTEST\0", 2, |cx| {
            let world = cx.world_mut().expect("world section exists");
            world.extend_from_slice(b"+migrated");
            Ok(())
        });
        let changed = reader.migrate_for(&policy, &migrations).expect("migrated");
        assert!(changed);
        assert_eq!(reader.header.sim_version, 3);
        assert_eq!(reader.world().expect("world").body, b"world-bytes+migrated");
        assert_eq!(reader.header.chain.migrated_from, Some((2, reader.save_id())));
    }

    #[test]
    fn other_game_other_sim_and_content_mismatch_get_their_codes() {
        let reader = MatchSaveReader::read_bytes(&sample_save().to_bytes().expect("encode")).expect("read");
        let content = base_header().content;
        let wrong_game = evaluate_version_policy(
            reader.header(),
            &VersionPolicy {
                running_game_id: "other.game",
                running_sim_tag: *b"SIMTEST\0",
                running_sim_version: 3,
                content: Some(&content),
                running_kind: Some(&SaveKind::ServerWorld),
                allow_kind_change: false,
                allow_content_change: false,
            },
            &SimSaveMigrations::default(),
        )
        .expect_err("wrong game");
        assert_eq!(wrong_game.code(), "match_save_other_game");

        let wrong_sim = evaluate_version_policy(
            reader.header(),
            &VersionPolicy {
                running_game_id: "regia.test",
                running_sim_tag: *b"OTHERSIM",
                running_sim_version: 3,
                content: Some(&content),
                running_kind: Some(&SaveKind::ServerWorld),
                allow_kind_change: false,
                allow_content_change: false,
            },
            &SimSaveMigrations::default(),
        )
        .expect_err("wrong sim");
        assert_eq!(wrong_sim.code(), "match_save_other_sim");

        let mut other_content = base_header().content;
        other_content.level = "other".to_owned();
        let mismatch = evaluate_version_policy(
            reader.header(),
            &VersionPolicy {
                running_game_id: "regia.test",
                running_sim_tag: *b"SIMTEST\0",
                running_sim_version: 3,
                content: Some(&other_content),
                running_kind: Some(&SaveKind::ServerWorld),
                allow_kind_change: false,
                allow_content_change: false,
            },
            &SimSaveMigrations::default(),
        )
        .expect_err("content mismatch");
        assert_eq!(mismatch.code(), "match_save_content_mismatch");
        assert!(mismatch.to_string().contains("level"));
    }

    #[test]
    fn every_cap_is_refused_naming_the_field() {
        let file = check_file_cap(MAX_MATCH_SAVE_BYTES + 1).expect_err("file cap");
        assert_eq!(file.code(), "match_save_too_large");
        assert!(file.to_string().contains("file"), "{file}");

        let mut writer = sample_save();
        let thumb = writer
            .set_thumbnail(1, vec![0; MAX_THUMBNAIL_BYTES as usize + 1])
            .expect_err("thumbnail cap");
        assert_eq!(thumb.code(), "match_save_too_large");
        assert!(thumb.to_string().contains("thumbnail"), "{thumb}");

        let pending = writer
            .set_pending(1, vec![0; MAX_SECTION_BYTES as usize + 1])
            .expect_err("section cap");
        assert_eq!(pending.code(), "match_save_too_large");
        assert!(pending.to_string().contains("pending"), "{pending}");

        let name = writer
            .set_game(&"n".repeat(MAX_SECTION_NAME_BYTES), 1, vec![1])
            .expect_err("name cap");
        assert_eq!(name.code(), "match_save_too_large");
        assert!(name.to_string().contains("name"), "{name}");

        writer.header_mut().paused.as_mut().expect("paused").by_name = "n".repeat(MAX_PAUSE_NAME_BYTES + 1);
        let pause_name = writer.to_bytes().expect_err("pause name cap");
        assert_eq!(pause_name.code(), "match_save_too_large");
        assert!(pause_name.to_string().contains("pause.by_name"), "{pause_name}");

        let mut seats = sample_seats();
        let stint = seats[0].stints[0].clone();
        seats[0].stints = vec![stint; MAX_STINTS_PER_SEAT + 1];
        let stints = sample_save().set_seats(1, &seats).expect_err("stint cap");
        assert_eq!(stints.code(), "match_save_too_large");
        assert!(stints.to_string().contains("stints"), "{stints}");

        let mut crowded = sample_save();
        for index in 0..MAX_GAME_SECTIONS {
            let added = crowded.set_game(&format!("g{index}"), 1, vec![1]);
            if index + 1 < MAX_GAME_SECTIONS {
                added.expect("a game section inside the cap");
            } else {
                let game = added.expect_err("one game section past the cap");
                assert_eq!(game.code(), "match_save_too_large");
                assert!(game.to_string().contains("game"), "{game}");
            }
        }
        let sections = crowded.to_bytes().expect_err("section count cap");
        assert_eq!(sections.code(), "match_save_too_large");
        assert!(sections.to_string().contains("sections"), "{sections}");
    }

    #[test]
    fn unsorted_or_duplicate_seats_are_corrupt() {
        let mut seats = sample_seats();
        seats.reverse();
        let error = sample_save().set_seats(1, &seats).expect_err("unsorted");
        assert_eq!(error.code(), "match_save_corrupt");
        assert!(error.to_string().contains("seats"), "{error}");

        let mut seats = sample_seats();
        seats[1].seat = seats[0].seat;
        let error = sample_save().set_seats(1, &seats).expect_err("duplicate");
        assert_eq!(error.code(), "match_save_corrupt");
        assert!(error.to_string().contains("seats"), "{error}");
    }

    #[test]
    fn write_atomic_round_trips_the_file() {
        let dir = regia_test_utils::TempDir::new("match-save");
        let path = dir.join("checkpoint.matchsave");
        let id = sample_save().write_atomic(&path).expect("write");
        let bytes = std::fs::read(&path).expect("read file");
        assert_eq!(id, SaveId(*blake3::hash(&bytes).as_bytes()));
        let reader = MatchSaveReader::read_bytes(&bytes).expect("parse");
        assert_eq!(reader.to_writer().to_bytes().expect("rewrite"), bytes);
    }

    /// Postcard's unsigned length prefix (LEB128).
    fn postcard_varint(mut n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut byte = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if n == 0 {
                break;
            }
        }
        out
    }

    /// Rewrite one section's declared length and the trailer, leaving the body bytes where they are.
    fn declare_section_length(bytes: &[u8], section: &str, len: u64) -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        let ranges = section_body_ranges(&bytes);
        let range = ranges
            .iter()
            .find(|(name, _)| name == section)
            .unwrap_or_else(|| panic!("missing section {section}"))
            .1
            .clone();
        let len_at = range.start - 40;
        bytes[len_at..len_at + 8].copy_from_slice(&len.to_le_bytes());
        let trailer_at = bytes.len() - 32;
        let trailer = blake3::hash(&bytes[..trailer_at]);
        bytes[trailer_at..].copy_from_slice(trailer.as_bytes());
        bytes
    }

    #[test]
    fn declared_section_length_over_the_cap_is_too_large_before_the_body_is_read() {
        // Spec 123 § 4.2: a length over the cap is `match_save_too_large` naming the field.
        // The declared length is enough to decide that. The body does not have to be present,
        // and it must not be copied first.
        let bytes = sample_save().to_bytes().expect("encode");
        let world = declare_section_length(&bytes, "world", MAX_WORLD_SECTION_BYTES + 1);
        let error = MatchSaveReader::read_bytes(&world).expect_err("world length over the cap");
        assert_eq!(error.code(), "match_save_too_large", "{error}");
        assert!(error.to_string().contains("world"), "{error}");

        let thumbnail = declare_section_length(&bytes, "thumbnail", MAX_THUMBNAIL_BYTES + 1);
        let error = MatchSaveReader::read_bytes(&thumbnail).expect_err("thumbnail length over the cap");
        assert_eq!(error.code(), "match_save_too_large", "{error}");
        assert!(error.to_string().contains("thumbnail"), "{error}");
    }

    #[test]
    fn seat_count_prefix_over_the_cap_is_too_large_before_the_records_are_decoded() {
        // The seats body is a postcard `Vec`. Its length prefix is the cap input. A prefix of
        // `MAX_SEAT_RECORDS + 1` with no records is `match_save_too_large` naming `seats`, before
        // postcard builds the `Vec`. The same order applies to each seat's stints and roles.
        let body = postcard_varint((MAX_SEAT_RECORDS as u64) + 1);
        let error = sample_save()
            .set_section(SECTION_SEATS, "seats", 1, body)
            .expect_err("seat count prefix over the cap");
        assert_eq!(error.code(), "match_save_too_large", "{error}");
        assert!(error.to_string().contains("seats"), "{error}");
        let text = error.to_string();
        assert!(
            text.contains(&(MAX_SEAT_RECORDS as u64 + 1).to_string()),
            "{text}"
        );
        assert!(text.contains(&MAX_SEAT_RECORDS.to_string()), "{text}");
    }

    #[test]
    fn migration_honors_an_accepted_content_change() {
        // Spec 123 § 10.4: after the sim version matches (including once the migrators have run),
        // a content difference is allowed when the game accepts it.
        let mut reader =
            MatchSaveReader::read_bytes(&sample_save().to_bytes().expect("encode")).expect("read");
        reader.header.sim_version = 2;
        let mut content = reader.header.content.clone();
        content.level = "other-level".to_owned();
        let policy = VersionPolicy {
            running_game_id: "regia.test",
            running_sim_tag: *b"SIMTEST\0",
            running_sim_version: 3,
            content: Some(&content),
            running_kind: Some(&SaveKind::ServerWorld),
            allow_kind_change: false,
            allow_content_change: true,
        };
        let mut migrations = SimSaveMigrations::default();
        migrations.register(*b"SIMTEST\0", 2, |_| Ok(()));
        reader
            .migrate_for(&policy, &migrations)
            .expect("an accepted content change survives migration");
        assert_eq!(reader.header().sim_version, 3);
    }

    #[test]
    fn migration_retires_the_pre_migration_state_check() {
        // Spec 123 § 10.5: after a migration the saved state check cannot apply. The migrated
        // world's own check replaces it. Verifying the pre-migration digest must fail.
        let mut reader =
            MatchSaveReader::read_bytes(&sample_save().to_bytes().expect("encode")).expect("read");
        reader.header.sim_version = 2;
        let old = reader.header.state_check.clone();
        let policy = VersionPolicy {
            running_game_id: "regia.test",
            running_sim_tag: *b"SIMTEST\0",
            running_sim_version: 3,
            content: None,
            running_kind: Some(&SaveKind::ServerWorld),
            allow_kind_change: false,
            allow_content_change: false,
        };
        let mut migrations = SimSaveMigrations::default();
        migrations.register(*b"SIMTEST\0", 2, |_| Ok(()));
        reader.migrate_for(&policy, &migrations).expect("migrated");
        let error = reader
            .verify_loaded_state(&old)
            .expect_err("the pre-migration digest cannot verify");
        assert_eq!(error.code(), "match_save_state_mismatch", "{error}");
    }

    #[test]
    fn a_refused_migration_leaves_the_loaded_save_unchanged() {
        // Spec 123 § 10: a content mismatch is a refusal. The steps run only for a save
        // that will load. A later refusal must not keep the step's writes, the bumped sim
        // version, the retired state check, or `migrated_from`.
        let mut reader =
            MatchSaveReader::read_bytes(&sample_save().to_bytes().expect("encode")).expect("read");
        reader.header.sim_version = 2;
        let saved_version = reader.header.sim_version;
        let saved_check = reader.header.state_check.clone();
        let saved_from = reader.header.chain.migrated_from;
        let saved_world = reader.world().expect("world").body.clone();
        let mut content = reader.header.content.clone();
        content.level = "other-level".to_owned();
        let policy = VersionPolicy {
            running_game_id: "regia.test",
            running_sim_tag: *b"SIMTEST\0",
            running_sim_version: 3,
            content: Some(&content),
            running_kind: Some(&SaveKind::ServerWorld),
            allow_kind_change: false,
            allow_content_change: false,
        };
        let mut migrations = SimSaveMigrations::default();
        migrations.register(*b"SIMTEST\0", 2, |cx| {
            let world = cx.world_mut().expect("world section exists");
            world.extend_from_slice(b"+migrated");
            Ok(())
        });
        let error = reader
            .migrate_for(&policy, &migrations)
            .expect_err("a content mismatch after the step is refused");
        assert_eq!(error.code(), "match_save_content_mismatch", "{error}");
        assert_eq!(reader.header.sim_version, saved_version);
        assert_eq!(reader.header.state_check, saved_check);
        assert_eq!(reader.header.chain.migrated_from, saved_from);
        assert_eq!(reader.world().expect("world").body, saved_world);

        // A step that fails after an earlier step wrote must roll those writes back too.
        reader.header.sim_version = 2;
        let mut policy = policy;
        policy.running_sim_version = 4;
        policy.content = None;
        let mut migrations = SimSaveMigrations::default();
        migrations.register(*b"SIMTEST\0", 2, |cx| {
            let world = cx.world_mut().expect("world section exists");
            world.extend_from_slice(b"+step2");
            Ok(())
        });
        migrations.register(*b"SIMTEST\0", 3, |_| {
            Err(MatchSaveError::corrupt("step 3 failed"))
        });
        let error = reader
            .migrate_for(&policy, &migrations)
            .expect_err("a failing later step refuses the migration");
        assert_eq!(error.code(), "match_save_corrupt", "{error}");
        assert_eq!(reader.header.sim_version, saved_version);
        assert_eq!(reader.header.state_check, saved_check);
        assert_eq!(reader.header.chain.migrated_from, saved_from);
        assert_eq!(reader.world().expect("world").body, saved_world);
    }

    #[test]
    fn v1_corpus_fixture_loads_and_rewrites_identically() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus/match-save/v1.matchsave");
        let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let reader = MatchSaveReader::read_bytes(&bytes).expect("corpus fixture loads");
        assert!(reader.pause().is_some(), "the fixture carries a pause section");
        assert_eq!(
            reader.header().paused.as_ref().map(|paused| paused.kind),
            Some(SavedPauseKind::Direct)
        );
        let rewritten = reader.to_writer().to_bytes().expect("rewrite");
        assert_eq!(
            rewritten, bytes,
            "a hand-written fixture must already be canonical"
        );
    }
}
