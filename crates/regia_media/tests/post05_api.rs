// SPDX-License-Identifier: MPL-2.0
//! Spec 50 API items: `video_latency` (§ 2.5), `VideoCommands` (§ 3.2) and the render-out
//! `Lockstep` (§ 7, [`VideoRenderLockstep`]). Fixed steps and counters only.

use std::io::Cursor;
use std::time::Duration;

use regia_app::prelude::*;
use regia_ecs::ecs::system::RunSystemOnce;
use regia_media::mux::{PatternClip, ToneAudio, pattern_index};
use regia_media::player::{ClockInput, ClockMode, LoopMode, PlayState, PlayerCore, VideoEvent};
use regia_media::plugin::{MediaFiles, VideoMessage, statuses};
use regia_media::session::{Session, SessionOptions};
use regia_media::{
    MediaPlugin, MediaSettings, SeekMode, VideoCommands, VideoPlayer, VideoPlayerState, VideoRenderLockstep,
};

const FRAME_NS: u64 = 40_000_000;

fn lockstep_core(frames: u32) -> PlayerCore {
    let clip = PatternClip::new(16, 8, frames, 25);
    let session =
        Session::open(Cursor::new(clip.to_webm()), &SessionOptions::default(), None).expect("opens");
    let info = session.info().clone();
    let mut core = PlayerCore::new();
    core.open(
        Box::new(session),
        info,
        ClockMode::Lockstep,
        LoopMode::Off,
        true,
        0.0,
    );
    core
}

fn shown(core: &PlayerCore) -> u32 {
    pattern_index(&core.presented().expect("presented").planes[0])
}

// ---- § 2.5 video_latency -------------------------------------------------------------------------

/// With a latency of `L` the picture due at `t + L` shows: at 25 fps with 10 ms steps, a latency of
/// 10 ms shows each picture one step earlier. The clock (the position) is the same either way.
#[test]
fn video_latency_presents_the_picture_due_at_t_plus_the_latency() {
    let dt = 10_000_000u64;
    for latency in [0u64, 10_000_000, 30_000_000] {
        let mut core = lockstep_core(10);
        core.set_video_latency_ns(latency);
        assert_eq!(core.video_latency_ns(), latency);
        let mut seen = Vec::new();
        let mut positions = Vec::new();
        for _ in 0..30 {
            core.tick(ClockInput::Step { dt_ns: dt });
            seen.push(shown(&core));
            positions.push(core.position_ns());
        }
        // Step n (from 0) is media time n * dt; the picture shown is floor((t + L) / 40 ms).
        let want: Vec<u32> = (0..30u64)
            .map(|n| ((n * dt + latency) / FRAME_NS).min(9) as u32)
            .collect();
        assert_eq!(seen, want, "latency {latency}");
        let clock: Vec<i64> = (0..30u64).map(|n| (n * dt) as i64).collect();
        assert_eq!(positions, clock, "the latency does not move the clock");
        assert_eq!(core.stats().frames_dropped, 0, "Lockstep never drops");
    }
}

/// The latency is capped at one second and survives a reopen and a close.
#[test]
fn video_latency_is_capped_and_kept_across_close() {
    let mut core = lockstep_core(4);
    core.set_video_latency_ns(u64::MAX);
    assert_eq!(core.video_latency_ns(), regia_media::player::MAX_VIDEO_LATENCY_NS);
    core.set_video_latency_ns(5_000_000);
    core.close();
    assert_eq!(core.video_latency_ns(), 5_000_000);
}

fn app(frames: u32) -> App {
    let mut files = MediaFiles::default();
    files.insert("movies/a.webm", PatternClip::new(16, 8, frames, 25).to_webm());
    let mut tone = PatternClip::new(16, 8, frames, 25);
    tone.audio = Some(ToneAudio {
        rate: 8_000,
        channels: 1,
        freq_hz: 300.0,
        amplitude: 0.5,
    });
    files.insert("movies/tone.webm", tone.to_webm());
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(files)
        .add_plugins(MediaPlugin);
    app
}

fn shown_in(app: &mut App, e: Entity) -> u32 {
    let mut state = app.world_mut().get_mut::<VideoPlayerState>(e).expect("state");
    pattern_index(&state.core_mut().presented().expect("presented").planes[0])
}

/// `MediaSettings::video_latency_ns` reaches every player; a player's own value wins; `video.status`
/// (`statuses`) reports it.
#[test]
fn settings_latency_reaches_players_and_a_player_value_wins() {
    let mut app = app(10);
    app.insert_resource(MediaSettings {
        lockstep_dt_ns: 10_000_000,
        video_latency_ns: 30_000_000,
        ..MediaSettings::default()
    });
    let spawn = |app: &mut App| {
        app.world_mut()
            .spawn(VideoPlayer {
                clock: ClockMode::Lockstep,
                ..VideoPlayer::new("movies/a.webm")
            })
            .id()
    };
    let (a, b) = (spawn(&mut app), spawn(&mut app));
    app.world_mut()
        .get_mut::<VideoPlayerState>(b)
        .expect("state")
        .set_video_latency_ns(Some(0));
    app.update(); // open (PreUpdate) and the first step at media time 0
    app.update(); // media time 10 ms
    // 10 ms + 30 ms latency = 40 ms: player a shows picture 1, player b (no latency) picture 0.
    assert_eq!((shown_in(&mut app, a), shown_in(&mut app, b)), (1, 0));
    let s = statuses(app.world_mut());
    let latency = |e: Entity| {
        s.iter()
            .find(|p| p.player == e.to_bits())
            .map(|p| p.video_latency_ns)
            .expect("status")
    };
    assert_eq!((latency(a), latency(b)), (30_000_000, 0));
}

// ---- § 3.2 VideoCommands --------------------------------------------------------------------------

fn run<T: Send + 'static>(app: &mut App, f: impl FnOnce(VideoCommands) -> T + Send + Sync + 'static) -> T {
    let mut f = Some(f);
    app.world_mut()
        .run_system_once(move |video: VideoCommands| f.take().map(|f| f(video)))
        .expect("system runs")
        .expect("ran once")
}

/// Every command of § 3.2 drives the player as the agent methods do.
#[test]
fn video_commands_drive_a_player_end_to_end() {
    let mut app = app(10);
    let e = app
        .world_mut()
        .spawn(VideoPlayer {
            clock: ClockMode::Lockstep,
            autoplay: false,
            ..VideoPlayer::default()
        })
        .id();
    // open: Lockstep opens synchronously, autoplay off waits in Ready.
    let opened = run(&mut app, move |mut v| v.open(e, "movies/a.webm"));
    assert_eq!(opened, Ok(PlayState::Ready));
    assert_eq!(
        app.world().get::<VideoPlayer>(e).map(|p| p.source.clone()),
        Some("movies/a.webm".to_string()),
        "the component follows, so the next frame does not reopen"
    );
    assert_eq!(run(&mut app, move |mut v| v.play(e)), Ok(PlayState::Playing));
    app.update();
    app.update();
    assert_eq!(run(&mut app, move |mut v| v.pause(e)), Ok(PlayState::Paused));
    let at = shown_in(&mut app, e);
    assert_eq!(run(&mut app, move |mut v| v.step(e, 3)), Ok(PlayState::Paused));
    assert_eq!(shown_in(&mut app, e), at + 3, "step presents exactly 3 pictures");
    assert_eq!(
        run(&mut app, move |mut v| v.seek_frame(e, 7, SeekMode::Accurate)),
        Ok(PlayState::Paused),
        "a Lockstep seek lands at once and returns to the state it left"
    );
    assert_eq!(shown_in(&mut app, e), 7);
    assert_eq!(
        run(&mut app, move |mut v| v.seek(e, 0.1, SeekMode::Accurate)),
        Ok(PlayState::Paused)
    );
    assert_eq!(shown_in(&mut app, e), 3, "0.1 s is picture 3 at 25 fps (0.12 s)");
    assert_eq!(
        run(&mut app, move |mut v| v.set_rate(e, 2.0)),
        Ok(PlayState::Paused)
    );
    assert_eq!(app.world().get::<VideoPlayer>(e).map(|p| p.rate), Some(2.0));
    let refused = run(&mut app, move |mut v| v.set_rate(e, 8.0));
    assert_eq!(refused.map_err(|err| err.code()), Err("rate_unsupported"));
    assert_eq!(run(&mut app, move |mut v| v.close(e)), Ok(PlayState::Closed));
    let bad = run(&mut app, move |mut v| v.play(e));
    assert_eq!(bad.map_err(|err| err.code()), Err("bad_state"));
    let ghost = app.world_mut().spawn_empty().id();
    let missing = run(&mut app, move |mut v| v.play(ghost));
    assert_eq!(missing.map_err(|err| err.code()), Err("player_not_found"));
    let refused = run(&mut app, move |mut v| v.open(e, "movies/missing.webm"));
    assert_eq!(refused.map_err(|err| err.code()), Err("source_not_found"));
    assert_eq!(run(&mut app, move |v| v.state(e)), Ok(PlayState::Failed));
}

/// `select_audio(None)` mutes and switches an `Audio` clock to `Game`; an index reopens with that
/// track at the current position; a wrong index is `track_not_found`. Both report `TracksChanged`.
#[test]
fn video_commands_select_audio_reopens_at_the_position() {
    let mut app = app(20);
    let e = app
        .world_mut()
        .spawn(VideoPlayer {
            clock: ClockMode::Lockstep,
            autoplay: false,
            ..VideoPlayer::default()
        })
        .id();
    assert_eq!(
        run(&mut app, move |mut v| v.open(e, "movies/tone.webm")),
        Ok(PlayState::Ready)
    );
    assert_eq!(run(&mut app, move |mut v| v.step(e, 5)), Ok(PlayState::Paused));
    let before = shown_in(&mut app, e);
    let wrong = run(&mut app, move |mut v| v.select_audio(e, Some(0)));
    assert_eq!(
        wrong.map_err(|err| err.code()),
        Err("track_not_found"),
        "track 0 is the video"
    );
    let muted = run(&mut app, move |mut v| v.select_audio(e, None));
    assert!(muted.is_ok(), "{muted:?}");
    assert!(
        app.world()
            .get::<VideoPlayerState>(e)
            .expect("state")
            .audio_disabled()
    );
    assert_eq!(
        app.world().get::<VideoPlayer>(e).and_then(|p| p.audio_track),
        None
    );
    assert_eq!(shown_in(&mut app, e), before, "the reopen keeps the position");
    let back = run(&mut app, move |mut v| v.select_audio(e, Some(1)));
    assert!(back.is_ok(), "{back:?}");
    assert!(
        !app.world()
            .get::<VideoPlayerState>(e)
            .expect("state")
            .audio_disabled()
    );
    assert_eq!(
        app.world().get::<VideoPlayer>(e).and_then(|p| p.audio_track),
        Some(1)
    );
    assert_eq!(shown_in(&mut app, e), before);
    app.update();
    let changed = app
        .world()
        .resource::<Messages<VideoMessage>>()
        .iter_current_update_messages()
        .filter(|m| m.event == VideoEvent::TracksChanged)
        .count();
    assert_eq!(changed, 2, "both selects report TracksChanged");
}

// ---- § 7 render-out forces Lockstep ------------------------------------------------------------------

/// While [`VideoRenderLockstep`] exists a `Game`-clock player runs `Lockstep` on the frame's time
/// step: it presents the integer rule's picture every frame (never drops, never buffers), holds on
/// a zero step, and gets its own clock back when the resource goes.
#[test]
fn render_out_runs_every_player_in_lockstep_and_gives_the_clock_back() {
    let mut app = app(30);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_nanos(FRAME_NS)));
    let e = app.world_mut().spawn(VideoPlayer::new("movies/a.webm")).id();
    app.insert_resource(VideoRenderLockstep);
    let mut seen = Vec::new();
    for _ in 0..6 {
        app.update();
        seen.push(shown_in(&mut app, e));
    }
    let state = app.world().get::<VideoPlayerState>(e).expect("state");
    assert_eq!(state.core().clock(), ClockMode::Lockstep);
    assert_eq!(state.render_lockstep_from(), Some(ClockMode::Game));
    // A held frame (zero step) shows the same picture.
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.update();
    let held = shown_in(&mut app, e);
    assert_eq!(
        held,
        *seen.last().expect("frames"),
        "a zero step holds the picture"
    );
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_nanos(FRAME_NS)));
    app.update();
    assert_eq!(
        shown_in(&mut app, e),
        held + 1,
        "the next step moves on by one picture"
    );
    // One picture per 40 ms frame from the first played frame on: consecutive, no gaps.
    for pair in seen.windows(2) {
        assert!(
            pair[1] == pair[0] + 1 || (pair[0] == 0 && pair[1] == 0),
            "{seen:?}"
        );
    }
    assert_eq!(
        app.world()
            .get::<VideoPlayerState>(e)
            .expect("state")
            .core()
            .stats()
            .frames_dropped,
        0
    );
    app.world_mut().remove_resource::<VideoRenderLockstep>();
    app.update();
    let state = app.world().get::<VideoPlayerState>(e).expect("state");
    assert_eq!(state.core().clock(), ClockMode::Game, "the clock comes back");
    assert_eq!(state.render_lockstep_from(), None);
}

/// An `External` player (a sequence's video section) keeps its clock under render-out: its host
/// steps it.
#[test]
fn render_out_leaves_external_players_to_their_host() {
    let mut app = app(10);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_nanos(FRAME_NS)));
    let e = app
        .world_mut()
        .spawn(VideoPlayer {
            clock: ClockMode::External,
            ..VideoPlayer::new("movies/a.webm")
        })
        .id();
    app.insert_resource(VideoRenderLockstep);
    for _ in 0..3 {
        app.update();
    }
    let state = app.world().get::<VideoPlayerState>(e).expect("state");
    assert_eq!(state.core().clock(), ClockMode::External);
    assert_eq!(state.render_lockstep_from(), None);
}
