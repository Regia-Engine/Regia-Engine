// SPDX-License-Identifier: MPL-2.0
//! Sprite frame clips: an animation built from sprite-sheet cells, each frame with its own
//! duration, stored as a data asset (`.data.ron`, type [`SpriteClip`]) and played on a 2D sprite
//! entity by [`SpriteClipPlayer`].
//!
//! A clip names its sheet (the atlas a [`Sprite`] draws), the cell grid (cell size, the pixel
//! offset of the first cell and the gap between cells) and an ordered list of frames. Each frame is
//! a grid cell (column, row) shown for `duration_ms` milliseconds; the same cell may appear more
//! than once. A looping clip starts over after its last frame; a clip that plays once holds its last
//! frame.
//!
//! The playback clock is an integer count of nanoseconds since the clip started, so the frame shown
//! depends only on the total time advanced, never on how that time was sliced into updates.
//!
//! | Schedule | System | Role |
//! |---|---|---|
//! | `Update` | [`resolve_sprite_clips`] | Load the clip a player names by path (and reload it after a hot reload) |
//! | `Update` (after `resolve_sprite_clips`) | [`play_sprite_clips`] | Advance players and point their [`Sprite`] at the current cell |

use regia_app::prelude::*;
use regia_asset::data_asset::{Asset, DataAssets};
use regia_asset::{AssetId, AssetServer};

use crate::sprite::{Sprite, SpriteSource};

/// Nanoseconds in one millisecond.
const NS_PER_MS: u64 = 1_000_000;

/// The most frames a clip holds. Frame lookup walks the list, so the cap bounds per-frame work.
pub const MAX_CLIP_FRAMES: usize = 4096;

/// The longest duration of one frame, in milliseconds (one hour).
pub const MAX_FRAME_DURATION_MS: u32 = 3_600_000;

/// One frame of a [`SpriteClip`]: a sheet cell and how long it shows.
#[derive(Reflect, Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[reflect(Default)]
pub struct ClipFrame {
    /// Cell column (0 = left).
    pub column: u32,
    /// Cell row (0 = top).
    pub row: u32,
    /// How long the frame shows, in milliseconds. Playback treats 0 as 1.
    pub duration_ms: u32,
}

impl Default for ClipFrame {
    fn default() -> Self {
        Self {
            column: 0,
            row: 0,
            duration_ms: 100,
        }
    }
}

impl ClipFrame {
    /// The cell (`column`, `row`) shown for `duration_ms` milliseconds.
    #[must_use]
    pub const fn new(column: u32, row: u32, duration_ms: u32) -> Self {
        Self {
            column,
            row,
            duration_ms,
        }
    }

    /// The duration playback uses, in nanoseconds (at least one millisecond).
    #[must_use]
    pub const fn duration_ns(&self) -> u64 {
        let ms = if self.duration_ms == 0 {
            1
        } else {
            self.duration_ms
        };
        ms as u64 * NS_PER_MS
    }
}

/// A sprite frame animation: frames cut from a sheet's cell grid, each with its own duration.
///
/// A data asset (`*.data.ron`, type path `regia_2d::frame_clip::SpriteClip`); register it with
/// `Sprite2dPlugin` (which does) or `RegisterDataAssetExt::register_data_asset`.
///
/// `fps` is an `f32`, so the clip is [`PartialEq`] and not [`Eq`].
#[derive(Reflect, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[reflect(Default)]
pub struct SpriteClip {
    /// The atlas the frames come from (a [`Sprite::atlas`] value). Empty keeps the sprite's atlas.
    pub sheet: String,
    /// Cell width in pixels.
    pub cell_width: u32,
    /// Cell height in pixels.
    pub cell_height: u32,
    /// Pixel offset `[x, y]` of the top-left cell from the sheet's top-left corner.
    pub sheet_offset: [u32; 2],
    /// Gap in pixels `[x, y]` between neighboring cells.
    pub spacing: [u32; 2],
    /// The frames, in play order.
    pub frames: Vec<ClipFrame>,
    /// Start over after the last frame (true) or hold it (false).
    pub looping: bool,
    /// Frames per second the clip was authored at. `0.0` (the default, and the value a file gets
    /// when it omits the field) means playback follows each frame's `duration_ms`.
    #[serde(default)]
    pub fps: f32,
}

impl Default for SpriteClip {
    fn default() -> Self {
        Self {
            sheet: String::new(),
            cell_width: 16,
            cell_height: 16,
            sheet_offset: [0, 0],
            spacing: [0, 0],
            frames: Vec::new(),
            looping: true,
            fps: 0.0,
        }
    }
}

impl Asset for SpriteClip {}

/// Why a [`SpriteClip`] is not playable as written ([`SpriteClip::validate`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SpriteClipError {
    /// A cell dimension is zero.
    #[error("the cell size must be at least 1 x 1 pixel (it is {0} x {1})")]
    EmptyCell(u32, u32),
    /// More than [`MAX_CLIP_FRAMES`] frames.
    #[error("a clip holds at most {MAX_CLIP_FRAMES} frames (it has {0})")]
    TooManyFrames(usize),
    /// A frame duration is zero or above [`MAX_FRAME_DURATION_MS`].
    #[error("frame {0} lasts {1} ms; a frame lasts 1 to {MAX_FRAME_DURATION_MS} ms")]
    BadDuration(usize, u32),
}

impl SpriteClipError {
    /// The agent protocol's error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EmptyCell(..) => "empty_cell",
            Self::TooManyFrames(_) => "too_many_frames",
            Self::BadDuration(..) => "bad_duration",
        }
    }
}

impl SpriteClip {
    /// Checks the cell size, the frame count and every duration.
    ///
    /// # Errors
    ///
    /// The first problem found, as a [`SpriteClipError`].
    pub fn validate(&self) -> Result<(), SpriteClipError> {
        if self.cell_width == 0 || self.cell_height == 0 {
            return Err(SpriteClipError::EmptyCell(self.cell_width, self.cell_height));
        }
        if self.frames.len() > MAX_CLIP_FRAMES {
            return Err(SpriteClipError::TooManyFrames(self.frames.len()));
        }
        if let Some((i, f)) = self
            .frames
            .iter()
            .enumerate()
            .find(|(_, f)| f.duration_ms == 0 || f.duration_ms > MAX_FRAME_DURATION_MS)
        {
            return Err(SpriteClipError::BadDuration(i, f.duration_ms));
        }
        Ok(())
    }

    /// The pixel rectangle `[x, y, w, h]` of the cell (`column`, `row`), origin top-left of the
    /// sheet. Offsets, sizes and indices are unchecked public values: the sum saturates.
    #[must_use]
    pub fn cell_rect(&self, column: u32, row: u32) -> [u32; 4] {
        let step_x = self.cell_width.saturating_add(self.spacing[0]);
        let step_y = self.cell_height.saturating_add(self.spacing[1]);
        [
            self.sheet_offset[0].saturating_add(step_x.saturating_mul(column)),
            self.sheet_offset[1].saturating_add(step_y.saturating_mul(row)),
            self.cell_width,
            self.cell_height,
        ]
    }

    /// The source rectangle of frame `index`, if the clip has it.
    #[must_use]
    pub fn frame_rect(&self, index: usize) -> Option<[u32; 4]> {
        self.frames.get(index).map(|f| self.cell_rect(f.column, f.row))
    }

    /// One pass through every frame, in nanoseconds (0 for an empty clip).
    #[must_use]
    pub fn cycle_ns(&self) -> u64 {
        self.frames
            .iter()
            .fold(0u64, |sum, f| sum.saturating_add(f.duration_ns()))
    }

    /// One pass through every frame, in milliseconds (durations of 0 count as 1).
    #[must_use]
    pub fn cycle_ms(&self) -> u64 {
        self.cycle_ns() / NS_PER_MS
    }

    /// The nanosecond at which frame `index` starts within one pass (`None` past the end).
    #[must_use]
    pub fn frame_start_ns(&self, index: usize) -> Option<u64> {
        if index >= self.frames.len() {
            return None;
        }
        Some(
            self.frames[..index]
                .iter()
                .fold(0u64, |sum, f| sum.saturating_add(f.duration_ns())),
        )
    }

    /// The frame shown `time_ns` nanoseconds after the clip started: wrapped by the cycle when
    /// looping, the last frame once a clip that plays once has ended. `None` for an empty clip.
    #[must_use]
    pub fn frame_at_ns(&self, time_ns: u64) -> Option<usize> {
        let cycle = self.cycle_ns();
        if self.frames.is_empty() || cycle == 0 {
            return None;
        }
        let t = if self.looping {
            time_ns % cycle
        } else if time_ns >= cycle {
            return Some(self.frames.len() - 1);
        } else {
            time_ns
        };
        let mut start = 0u64;
        for (i, f) in self.frames.iter().enumerate() {
            let end = start.saturating_add(f.duration_ns());
            if t < end {
                return Some(i);
            }
            start = end;
        }
        Some(self.frames.len() - 1)
    }
}

/// Plays a [`SpriteClip`] on the entity's [`Sprite`]: [`play_sprite_clips`] writes the current
/// cell into [`Sprite::source`] (and the clip's sheet into [`Sprite::atlas`] when it names one).
///
/// The clip is either inline ([`Self::clip`]) or loaded from a `.data.ron` asset path
/// ([`Self::clip_path`]); with a path, [`resolve_sprite_clips`] fills [`Self::clip`] from the loaded
/// asset and refreshes it after a hot reload.
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
#[require(Sprite)]
pub struct SpriteClipPlayer {
    /// Asset path of the clip (`….data.ron`). Empty plays [`Self::clip`] as written.
    pub clip_path: String,
    /// The clip being played.
    pub clip: SpriteClip,
    /// Advances with time when true; holds the current frame when false.
    pub playing: bool,
    /// Nanoseconds since the clip started (wrapped by the cycle when looping, capped at the end
    /// when it plays once).
    time_ns: u64,
    /// The loaded asset and generation [`Self::clip`] was copied from.
    #[reflect(ignore)]
    loaded: Option<(AssetId, u64)>,
    /// The path whose load failed, so the failure is logged once and not retried each frame.
    #[reflect(ignore)]
    failed: Option<String>,
}

impl Default for SpriteClipPlayer {
    fn default() -> Self {
        Self {
            clip_path: String::new(),
            clip: SpriteClip::default(),
            playing: true,
            time_ns: 0,
            loaded: None,
            failed: None,
        }
    }
}

impl SpriteClipPlayer {
    /// Plays `clip` (inline) from its start.
    #[must_use]
    pub fn new(clip: SpriteClip) -> Self {
        Self {
            clip,
            ..Self::default()
        }
    }

    /// Plays the clip asset at `path` from its start, once [`resolve_sprite_clips`] has loaded it.
    #[must_use]
    pub fn from_path(path: impl Into<String>) -> Self {
        Self {
            clip_path: path.into(),
            ..Self::default()
        }
    }

    /// Nanoseconds since the clip started.
    #[must_use]
    pub const fn time_ns(&self) -> u64 {
        self.time_ns
    }

    /// Moves the clock to `time_ns` nanoseconds after the start (wrapped or capped like playback).
    pub fn seek_ns(&mut self, time_ns: u64) {
        self.time_ns = self.normalized(time_ns);
    }

    /// Moves the clock to the start of frame `index` (clamped to the last frame).
    pub fn seek_frame(&mut self, index: usize) {
        let last = self.clip.frames.len().saturating_sub(1);
        self.time_ns = self.clip.frame_start_ns(index.min(last)).unwrap_or(0);
    }

    /// Starts over from the first frame.
    pub fn restart(&mut self) {
        self.time_ns = 0;
    }

    /// Advances the clock by `dt_ns` nanoseconds (nothing while paused).
    pub fn advance_ns(&mut self, dt_ns: u64) {
        if self.playing {
            self.time_ns = self.normalized(self.time_ns.saturating_add(dt_ns));
        }
    }

    /// Advances the clock by `dt` seconds, rounded to whole nanoseconds. Negative, zero and
    /// non-finite steps do nothing.
    pub fn update(&mut self, dt: f32) {
        if dt.is_finite() && dt > 0.0 {
            let ns = (f64::from(dt) * 1e9).round();
            // A float above u64::MAX saturates on the cast.
            self.advance_ns(ns as u64);
        }
    }

    /// The index of the frame shown now (`None` for an empty clip).
    #[must_use]
    pub fn frame_index(&self) -> Option<usize> {
        self.clip.frame_at_ns(self.time_ns)
    }

    /// The source rectangle shown now (`None` for an empty clip).
    #[must_use]
    pub fn source_rect(&self) -> Option<[u32; 4]> {
        self.frame_index().and_then(|i| self.clip.frame_rect(i))
    }

    /// Whether a clip that plays once has reached its end (always false when looping).
    #[must_use]
    pub fn finished(&self) -> bool {
        let cycle = self.clip.cycle_ns();
        !self.clip.looping && cycle > 0 && self.time_ns >= cycle
    }

    /// `time_ns` wrapped by the cycle (looping) or capped at its end (plays once).
    fn normalized(&self, time_ns: u64) -> u64 {
        let cycle = self.clip.cycle_ns();
        if cycle == 0 {
            0
        } else if self.clip.looping {
            time_ns % cycle
        } else {
            time_ns.min(cycle)
        }
    }
}

/// `Update`: for each [`SpriteClipPlayer`] with a [`SpriteClipPlayer::clip_path`], loads the clip
/// asset through [`DataAssets`] and copies it into [`SpriteClipPlayer::clip`]; after a hot reload
/// (a new [`DataAssets::generation`]) the copy is refreshed and the clock re-wrapped. A path that
/// does not load is logged once and keeps the previous clip. Without an [`AssetServer`] or a type
/// registry nothing loads.
#[tracing::instrument(skip_all)]
pub fn resolve_sprite_clips(
    server: Option<ResMut<AssetServer>>,
    registry: Option<Res<AppTypeRegistry>>,
    assets: Option<ResMut<DataAssets>>,
    mut players: Query<&mut SpriteClipPlayer>,
) {
    let (Some(mut server), Some(registry), Some(mut assets)) = (server, registry, assets) else {
        return;
    };
    for mut player in &mut players {
        if player.clip_path.is_empty() || player.failed.as_deref() == Some(player.clip_path.as_str()) {
            continue;
        }
        let current = match player.loaded {
            Some((id, generation))
                if assets
                    .get_reflect(id)
                    .is_some_and(|a| a.path.as_deref() == Some(player.clip_path.as_str())) =>
            {
                (generation != assets.generation(id)).then_some(id)
            }
            _ => {
                let path = player.clip_path.clone();
                let registry = registry.read();
                match assets.load_path(&mut server, &path, &registry) {
                    Ok(id) => Some(id),
                    Err(err) => {
                        tracing::warn!(target: "regia_2d", path = %path, "sprite clip did not load: {err}");
                        player.failed = Some(path);
                        continue;
                    }
                }
            }
        };
        let Some(id) = current else { continue };
        let generation = assets.generation(id);
        if let Some(clip) = assets.get::<SpriteClip>(id) {
            let clip = clip.clone();
            let player = &mut *player;
            player.clip = clip;
            player.loaded = Some((id, generation));
            player.failed = None;
            player.time_ns = player.normalized(player.time_ns);
        } else {
            tracing::warn!(target: "regia_2d", path = %player.clip_path, "asset is not a sprite clip");
            player.failed = Some(player.clip_path.clone());
        }
    }
}

/// `Update`: advances every playing [`SpriteClipPlayer`] by the frame time and points its
/// [`Sprite`] at the current cell (and at the clip's sheet, when the clip names one). A sprite
/// whose clip has no frames is left as it is.
#[tracing::instrument(skip_all)]
pub fn play_sprite_clips(time: Res<Time>, mut players: Query<(&mut SpriteClipPlayer, &mut Sprite)>) {
    // The delta is whole nanoseconds already: no float rounding enters the clock.
    let dt_ns = u64::try_from(time.delta().as_nanos()).unwrap_or(u64::MAX);
    for (mut player, mut sprite) in &mut players {
        player.advance_ns(dt_ns);
        apply_to_sprite(&player, &mut sprite);
    }
}

/// Writes `player`'s current cell (and sheet) into `sprite`, touching only what changed.
pub fn apply_to_sprite(player: &SpriteClipPlayer, sprite: &mut Mut<'_, Sprite>) {
    let Some(rect) = player.source_rect() else {
        return;
    };
    let source = SpriteSource::Rect { rect };
    if sprite.source != source {
        sprite.source = source;
    }
    if !player.clip.sheet.is_empty() && sprite.atlas != player.clip.sheet {
        sprite.atlas.clone_from(&player.clip.sheet);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_asset::data_asset::{DataAssetFile, RegisterDataAssetExt};

    fn walk() -> SpriteClip {
        SpriteClip {
            sheet: "sprites/hero.atlas.ron".into(),
            cell_width: 16,
            cell_height: 24,
            sheet_offset: [2, 4],
            spacing: [1, 2],
            frames: vec![
                ClipFrame::new(0, 1, 100),
                ClipFrame::new(1, 1, 50),
                ClipFrame::new(2, 1, 150),
            ],
            looping: true,
            fps: 0.0,
        }
    }

    const MS: u64 = NS_PER_MS;

    #[test]
    fn each_frame_shows_for_its_own_duration() {
        let clip = walk();
        assert_eq!(clip.cycle_ms(), 300);
        assert_eq!(clip.frame_at_ns(0), Some(0));
        assert_eq!(clip.frame_at_ns(100 * MS - 1), Some(0));
        assert_eq!(clip.frame_at_ns(100 * MS), Some(1));
        assert_eq!(clip.frame_at_ns(150 * MS - 1), Some(1));
        assert_eq!(clip.frame_at_ns(150 * MS), Some(2));
        assert_eq!(clip.frame_at_ns(299 * MS), Some(2));
    }

    #[test]
    fn a_looping_clip_wraps_and_a_one_shot_clip_holds_its_last_frame() {
        let mut clip = walk();
        assert_eq!(clip.frame_at_ns(300 * MS), Some(0));
        assert_eq!(clip.frame_at_ns(420 * MS), Some(1));
        clip.looping = false;
        assert_eq!(clip.frame_at_ns(300 * MS), Some(2));
        assert_eq!(clip.frame_at_ns(u64::MAX), Some(2));

        let mut player = SpriteClipPlayer::new(clip);
        player.advance_ns(10_000 * MS);
        assert!(player.finished());
        assert_eq!(player.frame_index(), Some(2));
        assert_eq!(player.time_ns(), 300 * MS, "a one-shot clock stops at the end");
    }

    #[test]
    fn cell_rects_step_by_cell_size_plus_spacing_from_the_offset() {
        let clip = walk();
        assert_eq!(clip.cell_rect(0, 0), [2, 4, 16, 24]);
        assert_eq!(clip.cell_rect(2, 1), [2 + 2 * 17, 4 + 26, 16, 24]);
        assert_eq!(clip.frame_rect(1), Some([2 + 17, 4 + 26, 16, 24]));
        assert_eq!(clip.frame_rect(3), None);
        assert_eq!(
            clip.cell_rect(u32::MAX, u32::MAX)[..2],
            [u32::MAX, u32::MAX],
            "saturates"
        );
    }

    #[test]
    fn the_frame_depends_only_on_total_time_not_the_slices() {
        let mut whole = SpriteClipPlayer::new(walk());
        whole.advance_ns(1_234 * MS + 7);
        let mut sliced = SpriteClipPlayer::new(walk());
        for _ in 0..1_234 {
            sliced.advance_ns(MS);
        }
        sliced.advance_ns(7);
        assert_eq!(whole.time_ns(), sliced.time_ns());
        assert_eq!(whole.frame_index(), sliced.frame_index());
        assert_eq!(whole.time_ns(), (1_234 * MS + 7) % (300 * MS));
    }

    #[test]
    fn a_paused_player_holds_and_seeking_lands_on_frame_starts() {
        let mut player = SpriteClipPlayer::new(walk());
        player.playing = false;
        player.update(5.0);
        assert_eq!(player.time_ns(), 0);
        player.seek_frame(2);
        assert_eq!(player.time_ns(), 150 * MS);
        assert_eq!(player.frame_index(), Some(2));
        player.seek_frame(99);
        assert_eq!(player.frame_index(), Some(2), "clamped to the last frame");
        player.seek_ns(310 * MS);
        assert_eq!(player.time_ns(), 10 * MS, "wrapped like playback");
        player.update(f32::NAN);
        player.update(-1.0);
        assert_eq!(player.time_ns(), 10 * MS);
    }

    #[test]
    fn an_empty_clip_shows_nothing_and_never_panics() {
        let mut player = SpriteClipPlayer::new(SpriteClip::default());
        player.update(1.0);
        player.seek_frame(3);
        assert_eq!(player.frame_index(), None);
        assert_eq!(player.source_rect(), None);
        assert!(!player.finished());
    }

    #[test]
    fn validate_reports_each_problem_with_its_code() {
        assert_eq!(walk().validate(), Ok(()));
        let mut clip = walk();
        clip.cell_width = 0;
        assert_eq!(clip.validate().map_err(|e| e.code()), Err("empty_cell"));
        let mut clip = walk();
        clip.frames[1].duration_ms = 0;
        assert_eq!(clip.validate(), Err(SpriteClipError::BadDuration(1, 0)));
        let mut clip = walk();
        clip.frames = vec![ClipFrame::default(); MAX_CLIP_FRAMES + 1];
        assert_eq!(clip.validate().map_err(|e| e.code()), Err("too_many_frames"));
        // Playback still treats a zero duration as one millisecond.
        assert_eq!(ClipFrame::new(0, 0, 0).duration_ns(), MS);
    }

    #[test]
    fn a_clip_round_trips_through_the_data_asset_envelope() {
        let mut app = App::new();
        app.register_data_asset::<SpriteClip>();
        let registry = app.world().resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let text = DataAssetFile::to_ron(&walk(), &registry).expect("writes");
        assert!(text.contains("regia_2d::frame_clip::SpriteClip"), "{text}");
        let back = DataAssetFile::parse(&text, &registry).expect("reads");
        assert_eq!(back.value.downcast_ref::<SpriteClip>(), Some(&walk()));
    }

    #[test]
    fn a_player_drives_its_sprite_source_and_sheet() {
        let mut world = World::new();
        let entity = world.spawn(SpriteClipPlayer::new(walk())).id();
        world.insert_resource(Time::default());
        let mut schedule = Schedule::default();
        schedule.add_systems(play_sprite_clips);
        schedule.run(&mut world);
        let sprite = world.get::<Sprite>(entity).expect("required sprite");
        assert_eq!(sprite.atlas, "sprites/hero.atlas.ron");
        assert_eq!(
            sprite.source,
            SpriteSource::Rect {
                rect: walk().cell_rect(0, 1)
            }
        );

        let mut player = world.get_mut::<SpriteClipPlayer>(entity).expect("player");
        player.seek_frame(2);
        player.playing = false;
        schedule.run(&mut world);
        let sprite = world.get::<Sprite>(entity).expect("sprite");
        assert_eq!(
            sprite.source,
            SpriteSource::Rect {
                rect: walk().cell_rect(2, 1)
            }
        );
    }

    #[test]
    fn resolve_sprite_clips_loads_by_path_reloads_on_generation_and_keeps_fallback_on_missing() {
        use regia_asset::data_asset::DATA_ASSET_TYPE_PATH;
        use regia_asset::{
            AssetManifest, AssetServerSettings, COOKED_FORMAT_VERSION, CookedHeader, ManifestEntry,
            cooked_cache_dir, cooked_file_name, encode_cooked_file, pack_importer_version,
        };
        use regia_core::id::TypePathHash;

        let root = regia_test_utils::unique_temp_dir("resolve_sprite_clips");
        let cache = cooked_cache_dir(&root, "linux");
        std::fs::create_dir_all(&cache).expect("cache dir");

        let mut app = App::new();
        app.register_data_asset::<SpriteClip>();
        let registry = app.world().resource::<AppTypeRegistry>().clone();

        let clip_path = "anim/hero_walk.data.ron";
        let id = AssetId::sub_asset(AssetId::NIL, clip_path);
        let write_cooked = |clip: &SpriteClip| {
            let guard = registry.read();
            let ron = DataAssetFile::to_ron(clip, &guard).expect("serialize");
            let payload = ron.as_bytes();
            let header = CookedHeader {
                format_version: COOKED_FORMAT_VERSION,
                type_tag: TypePathHash::of(DATA_ASSET_TYPE_PATH),
                asset_id: id,
                importer_version: pack_importer_version(1, 0, 0),
                dependencies: Vec::new(),
                payload_len: payload.len() as u64,
            };
            let bytes = encode_cooked_file(&header, payload).expect("encode");
            std::fs::write(cache.join(cooked_file_name(id)), bytes).expect("write cooked");
        };

        let first = walk();
        write_cooked(&first);
        let manifest = AssetManifest {
            entries: vec![ManifestEntry {
                id,
                path: clip_path.to_owned(),
                type_path: DATA_ASSET_TYPE_PATH.to_owned(),
            }],
        };
        manifest.write_to_cache(&cache).expect("manifest");
        let server = AssetServer::open(AssetServerSettings {
            project_root: root.clone(),
            platform: "linux".into(),
            content_dir: None,
        })
        .expect("server");

        let mut world = World::new();
        world.insert_resource(registry.clone());
        world.insert_resource(server);
        world.insert_resource(DataAssets::default());
        world.insert_resource(Time::default());

        let loaded_entity = world.spawn(SpriteClipPlayer::from_path(clip_path)).id();
        let mut missing_player = SpriteClipPlayer::new(first.clone());
        missing_player.clip_path = "anim/missing.data.ron".into();
        let missing_entity = world.spawn(missing_player).id();

        let mut schedule = Schedule::default();
        schedule.add_systems((resolve_sprite_clips, play_sprite_clips).chain());
        schedule.run(&mut world);

        let player = world.get::<SpriteClipPlayer>(loaded_entity).expect("player");
        assert_eq!(player.clip, first);
        assert_eq!(player.loaded, Some((id, 0)));
        assert_eq!(player.failed, None);
        let sprite = world.get::<Sprite>(loaded_entity).expect("sprite");
        assert_eq!(sprite.atlas, first.sheet);
        assert_eq!(
            sprite.source,
            SpriteSource::Rect {
                rect: first.cell_rect(0, 1)
            }
        );

        let missing = world.get::<SpriteClipPlayer>(missing_entity).expect("missing");
        assert_eq!(missing.clip, first, "failed load keeps the previous clip");
        assert_eq!(missing.failed.as_deref(), Some("anim/missing.data.ron"));

        // Hot reload: replace the cooked clip with a shorter cycle and verify refresh + clock re-wrap.
        world
            .get_mut::<SpriteClipPlayer>(loaded_entity)
            .expect("player")
            .seek_ns(250 * MS);
        let updated = SpriteClip {
            sheet: "sprites/hero_v2.atlas.ron".into(),
            cell_width: 32,
            cell_height: 32,
            sheet_offset: [0, 0],
            spacing: [0, 0],
            frames: vec![ClipFrame::new(0, 0, 60), ClipFrame::new(1, 0, 60)],
            looping: true,
            fps: 0.0,
        };
        write_cooked(&updated);
        world.resource_scope(|world, mut server: Mut<AssetServer>| {
            let mut assets = world.resource_mut::<DataAssets>();
            let guard = registry.read();
            let reloaded = assets.reload(&mut server, id, &guard).expect("reload");
            assert!(reloaded.is_some());
        });
        schedule.run(&mut world);

        let player = world.get::<SpriteClipPlayer>(loaded_entity).expect("player");
        assert_eq!(player.clip, updated);
        assert_eq!(player.loaded, Some((id, 1)));
        assert_eq!(player.time_ns(), (250 * MS) % (120 * MS));
        let sprite = world.get::<Sprite>(loaded_entity).expect("sprite");
        assert_eq!(sprite.atlas, "sprites/hero_v2.atlas.ron");
        assert_eq!(
            sprite.source,
            SpriteSource::Rect {
                rect: updated.cell_rect(0, 0)
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
