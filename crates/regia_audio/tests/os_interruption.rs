// SPDX-License-Identifier: MPL-2.0
//! The OS observer is process-wide. Run its public entry point with a single app consuming events.

use regia_app::App;
use regia_audio::{
    Audio, AudioInterruption, AudioPlugin, AudioSession, AudioSettings, queue_os_interruption,
};

#[test]
fn observer_events_reach_the_next_audio_frame_once() {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins(AudioPlugin);
    app.update();
    assert!(!app.world().resource::<Audio>().output_suspended());

    std::thread::spawn(|| queue_os_interruption(AudioInterruption::Began))
        .join()
        .expect("observer thread");
    assert_eq!(app.world().resource::<AudioSession>().interruption_count(), 0);
    app.update();
    assert!(app.world().resource::<Audio>().output_suspended());
    assert_eq!(app.world().resource::<AudioSession>().interruption_count(), 1);

    std::thread::spawn(|| queue_os_interruption(AudioInterruption::Ended { should_resume: true }))
        .join()
        .expect("observer thread");
    assert!(app.world().resource::<Audio>().output_suspended());
    app.update();
    assert!(!app.world().resource::<Audio>().output_suspended());
    app.update();
    let session = app.world().resource::<AudioSession>();
    assert!(!session.interrupted());
    assert_eq!((session.interruption_count(), session.restarts()), (1, 1));
}
