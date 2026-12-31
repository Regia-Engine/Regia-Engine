// SPDX-License-Identifier: MPL-2.0
//! A presenter clock for hosts that draw their own frames, offscreen, for a recording.
//!
//! While nothing is recorded the clock follows real time. While a recording runs it moves one
//! video frame per drawn frame, and only when there is something to show: a call on the stage,
//! time asked for with [`Presenter::record_hold`], or a game a script waits for. In between (the
//! script is reading a file, a build runs, the encoder is behind) it stands still, no frame is
//! due, and the wait leaves no trace in the video. The same calls therefore give the same number
//! of frames on every machine, and two runs that differ only in what the overlay paints stay
//! aligned.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::{Presenter, RecordState};

/// Times closer than this count as the same, in seconds: far below one frame at any rate.
pub(crate) const SAME_TIME_S: f64 = 1e-6;

/// What [`FilmClock::advance`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilmStep {
    /// Nothing is recorded: the clock moved by the real time passed in.
    Live,
    /// The clock moved one video frame, this long; what the app simulates should do the same.
    Filmed(Duration),
    /// A recording runs and there is nothing to show: the clock stands still.
    Still,
}

/// The host's side of a presenter made with [`Presenter::filmed`].
pub struct FilmClock {
    presenter: Presenter,
    /// The clock's seconds, as `f64` bits.
    seconds: Arc<AtomicU64>,
}

impl Presenter {
    /// A presenter, off, with the clock the host moves (see the module docs).
    pub fn filmed() -> (Self, FilmClock) {
        let seconds = Arc::new(AtomicU64::new(0f64.to_bits()));
        let read = Arc::clone(&seconds);
        let presenter = Self::with_clock(move || f64::from_bits(read.load(Ordering::Acquire)));
        let clock = FilmClock {
            presenter: presenter.clone(),
            seconds,
        };
        (presenter, clock)
    }
}

impl FilmClock {
    /// Moves the clock for the frame that begins; `real` is the time since the last call. Call it
    /// once per frame, before the app's update, and give what the app simulates the same step.
    /// `running` keeps the film going although no call is on the stage, for an app whose work the
    /// viewer should see, such as a game a script waits for.
    pub fn advance(&self, real: Duration, running: bool) -> FilmStep {
        let status = self.presenter.record_status();
        if status.state != RecordState::Recording {
            self.add(real.as_secs_f64());
            return FilmStep::Live;
        }
        let wanted = running || self.presenter.is_presenting() || self.presenter.holding_s() > 0.0;
        if !wanted || !self.presenter.record_has_room() {
            return FilmStep::Still;
        }
        let step = 1.0 / f64::from(status.fps.max(1));
        self.add(step);
        FilmStep::Filmed(Duration::from_secs_f64(step))
    }

    /// Seconds on the clock.
    pub fn seconds(&self) -> f64 {
        f64::from_bits(self.seconds.load(Ordering::Acquire))
    }

    // One writer: the host's frame loop.
    fn add(&self, seconds: f64) {
        self.seconds
            .store((self.seconds() + seconds).to_bits(), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Admission, Call};

    #[test]
    fn the_clock_follows_real_time_until_a_recording_runs() {
        let (presenter, clock) = Presenter::filmed();
        assert_eq!(clock.advance(Duration::from_millis(250), false), FilmStep::Live);
        assert!((clock.seconds() - 0.25).abs() < 1e-9);
        presenter.start(None).expect("start");
        let call = Call {
            seq: 1,
            what: "scene.save".into(),
            why: None,
            route: Vec::new(),
            keys: None,
        };
        assert_eq!(presenter.admit(&call), Admission::Later);
        assert!(presenter.is_presenting());
        clock.advance(Duration::from_secs(1), false);
        assert_eq!(presenter.admit(&call), Admission::Now);
        assert!(!presenter.is_presenting());
    }

    #[cfg(feature = "record")]
    #[test]
    fn a_recording_steps_by_frames_and_only_for_calls_and_holds() {
        let folder = regia_test_utils::TempDir::new("film_clock");
        let (presenter, clock) = Presenter::filmed();
        presenter.start(None).expect("start");
        presenter
            .record_start(crate::RecordRequest {
                file: folder.path().join("a.webm"),
                shown: "a.webm".into(),
                project: folder.path().into(),
                fps: 10,
                private: Vec::new(),
            })
            .expect("record");
        let real = Duration::from_secs(5);
        assert_eq!(clock.advance(real, false), FilmStep::Still, "nothing to show");
        let hold = presenter.record_hold(0.45).expect("hold");
        assert_eq!(hold.frames, 0);
        let mut filmed = 0;
        while clock.advance(real, false) != FilmStep::Still {
            filmed += 1;
            assert!(filmed < 100, "the hold ends");
        }
        assert_eq!(filmed, 5, "0.45 s at 10 fps, rounded up to whole frames");
        assert!((clock.seconds() - 0.5).abs() < 1e-9);
        assert_eq!(presenter.record_hold(0.0).expect("hold").holding_s, 0.0);
        assert!(
            matches!(clock.advance(real, true), FilmStep::Filmed(_)),
            "a wait runs"
        );
    }
}
