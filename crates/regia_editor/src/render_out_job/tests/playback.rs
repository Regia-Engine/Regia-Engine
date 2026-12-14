// SPDX-License-Identifier: MPL-2.0
//! Regression coverage for the shot playback pause owned by a Render movie run.

use super::*;
use regia_framework::shots::ShotPlayer;

fn shot_player(playing: bool) -> ShotPlayer {
    let pose = regia_framework::sequencer::edit::timeline::CutPose {
        position: [0.0, 1.0, 0.0],
        rotation: [0.0, 0.0, 0.0, 1.0],
        fov_degrees: 50.0,
    };
    let list = regia_framework::sequencer::edit::timeline::new_shot_list(pose, 2.0, 30.0).expect("list");
    let mut shots = ShotPlayer::default();
    shots.load(list);
    shots.seek(0.5);
    if playing {
        shots.play();
    }
    shots
}

#[test]
fn snapshot_write_failure_preserves_shot_playback() {
    for playing in [false, true] {
        let root = project("snapshot-failure-playback");
        let mut sequence = Sequence::from_ron(SEQUENCE).expect("sequence");
        sequence.markers.push(regia_framework::sequencer::Marker {
            name: "unsaved".into(),
            time: 1.0,
            payload: String::new(),
        });
        let mut world = world_with_open_sequence(&root, sequence);
        let shots = shot_player(playing);
        let list = shots.sequence().cloned();
        world.insert_resource(shots);
        // A file blocks the snapshot directory, independently of OS permission behavior.
        regia_test_utils::write_atomic(&root.join(".regia"), b"not a directory").expect("block snapshot");
        let error = start(&mut world, &small(Some(4))).expect_err("snapshot cannot be written");
        assert_eq!(reason(&error).as_deref(), Some("render_movie_bad_sequence"));
        let shots = world.resource::<ShotPlayer>();
        assert_eq!(shots.is_playing(), playing);
        assert_eq!(shots.time(), 0.5);
        assert_eq!(shots.sequence(), list.as_ref());
        assert!(world.get_resource::<RenderMovieJob>().is_none());
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[test]
fn host_refusal_preserves_paused_shots_and_removes_unsaved_snapshot() {
    let root = project("host-failure-playback");
    let mut sequence = Sequence::from_ron(SEQUENCE).expect("sequence");
    sequence.markers.push(regia_framework::sequencer::Marker {
        name: "unsaved".into(),
        time: 1.0,
        payload: String::new(),
    });
    let mut world = world_with_open_sequence(&root, sequence);
    world.insert_resource(shot_player(false));
    assert!(start(&mut world, &small(Some(4))).is_err(), "no host");
    let shots = world.resource::<ShotPlayer>();
    assert!(!shots.is_playing());
    assert_eq!(shots.time(), 0.5);
    assert!(shots.sequence().is_some());
    assert!(!root.join(snapshot_path(SEQ)).exists());
    assert!(world.get_resource::<RenderMovieJob>().is_none());
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn every_terminal_path_restores_only_previously_playing_shots_once() {
    for playing in [false, true] {
        for state in [MovieState::Done, MovieState::Cancelled, MovieState::Failed] {
            let mut world = World::new();
            let mut shots = shot_player(playing);
            let list = shots.sequence().cloned();
            shots.pause();
            world.insert_resource(shots);
            let run = RenderMovieJob {
                job: 1,
                job_text: String::new(),
                settings: small(Some(4)),
                state: MovieState::Running,
                frame: 0,
                frames: 4,
                first_hash: None,
                manifest: None,
                error: None,
                snapshot: None,
                resume_shots: playing,
                cancel: CancelToken::new(),
                cancel_sent: false,
                reported: None,
            };
            publish_row(&mut world, &run);
            world.insert_resource(run.clone());
            if state == MovieState::Failed {
                // A missing host exercises tick's progress-error cleanup, not just end().
                tick(&mut world);
            } else {
                end(&mut world, RenderMovieJob { state, ..run });
            }
            assert_eq!(world.resource::<RenderMovieJob>().state, state);
            assert!(world.resource::<BackgroundTasks>().rows().is_empty());
            let shots = world.resource::<ShotPlayer>();
            assert_eq!(shots.is_playing(), playing, "{state:?}");
            assert_eq!(shots.time(), 0.5);
            assert_eq!(shots.sequence(), list.as_ref());
            world.resource_mut::<ShotPlayer>().pause();
            tick(&mut world);
            assert!(!world.resource::<ShotPlayer>().is_playing(), "restore only once");
        }
    }
}

#[test]
fn real_jobs_hold_and_restore_the_shot_clock_on_completion_and_cancel() {
    for playing in [false, true] {
        for cancelled in [false, true] {
            let root = project("job-playback");
            let mut app = gpu_app(&root);
            assert!(has_renderer(&mut app), "this regression requires lavapipe");
            let shots = shot_player(playing);
            let list = shots.sequence().cloned();
            app.world_mut().insert_resource(shots);
            let started = render_movie(
                app.world_mut(),
                &json!({
                    "sequence": SEQ, "width": 48, "height": 32,
                    "fps": 10, "end": 4,
                }),
            )
            .expect("agent start");
            assert_eq!(started["state"], "running");
            assert!(!app.world().resource::<ShotPlayer>().is_playing());
            let busy = start(app.world_mut(), &small(Some(4))).expect_err("already running");
            assert_eq!(reason(&busy).as_deref(), Some("render_movie_busy"));
            assert!(!app.world().resource::<ShotPlayer>().is_playing());
            if cancelled {
                assert!(cancel(app.world_mut()));
            }
            let run = run_editor_job(&mut app);
            assert_eq!(
                run.state,
                if cancelled {
                    MovieState::Cancelled
                } else {
                    MovieState::Done
                },
                "{:?}",
                run.error,
            );
            let shots = app.world().resource::<ShotPlayer>();
            assert_eq!(shots.is_playing(), playing);
            assert_eq!(shots.time(), 0.5);
            assert_eq!(shots.sequence(), list.as_ref());
            app.world_mut().resource_mut::<ShotPlayer>().pause();
            let status = render_movie_status(app.world_mut(), &json!({})).expect("agent status");
            assert_eq!(status["state"], run.state.name());
            assert!(!app.world().resource::<ShotPlayer>().is_playing());
            drop(app);
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }
}

// `ShotPlayer::seek` leaves a playing non-looping list on its last frame until `advance`
// stops it. Resume must put that clock back where `start` paused it.
#[test]
fn resume_keeps_a_playing_shot_list_parked_on_its_last_frame() {
    for state in [MovieState::Done, MovieState::Cancelled, MovieState::Failed] {
        let mut world = World::new();
        let mut shots = shot_player(true);
        // Kept as `Option` so the assertion below can call `list.as_ref()`, the same comparison
        // as the other playback tests. `ShotSequence` itself has no `as_ref`.
        let list = shots.sequence().cloned();
        let duration = list.as_ref().expect("list").duration();
        shots.seek(duration);
        assert!(shots.is_playing());
        assert!(shots.is_finished());
        assert!(!shots.is_looping());
        assert_eq!(shots.time(), duration);
        // `start` records the playing bit, then pauses in place.
        shots.pause();
        world.insert_resource(shots);
        let run = RenderMovieJob {
            job: 1,
            job_text: String::new(),
            settings: small(Some(4)),
            state: MovieState::Running,
            frame: 0,
            frames: 4,
            first_hash: None,
            manifest: None,
            error: None,
            snapshot: None,
            resume_shots: true,
            cancel: CancelToken::new(),
            cancel_sent: false,
            reported: None,
        };
        publish_row(&mut world, &run);
        world.insert_resource(run.clone());
        if state == MovieState::Failed {
            tick(&mut world);
        } else {
            end(&mut world, RenderMovieJob { state, ..run });
        }
        let shots = world.resource::<ShotPlayer>();
        assert_eq!(
            shots.time(),
            duration,
            "{state:?}: resume must keep a playing list parked on its last frame"
        );
        assert!(shots.is_playing(), "{state:?}");
        assert_eq!(shots.sequence(), list.as_ref());
        assert!(!world.resource::<RenderMovieJob>().resume_shots);
    }
}
