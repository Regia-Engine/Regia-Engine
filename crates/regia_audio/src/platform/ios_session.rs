// SPDX-License-Identifier: MPL-2.0
//! The audio session (spec 140 § 6.4, ADR-10925): the category the game asks iOS for, and
//! interruptions (a phone call, an alarm, Siri), as a platform-neutral state machine plus the iOS
//! `AVAudioSession` half.
//!
//! cpal drives RemoteIO through `AVAudioSession` but chooses no category, so iOS would use its
//! default (solo ambient: other apps' music stops). Before the first output stream opens,
//! [`crate::AudioPlugin`] sets the category of the [`AudioSession`] resource (`ambient` unless the
//! game inserted another one before the plugin). An interruption that begins pauses the output
//! like the audio half of `Suspended`; when it ends, the session is reactivated and the output
//! restarted, and a restart that fails (or an end that arrives while the app is suspended) is
//! retried on the next `Resumed`. While an interruption lasts, no resume path (lifecycle, output
//! gate, the resume and stall-watchdog retries, a resume a render-out take deferred) re-opens the
//! output. A `Resumed` first applies the notifications queued while frames were stopped, then
//! reactivates a pending session, then opens the output. An interruption's end releases only its
//! own hold: while every surface is hidden (or the activity is paused, or the output gate's
//! slow-frame pause holds) the session is reactivated and the output stays paused until that hold
//! lifts.
//!
//! Every platform runs the state machine: a dev build injects interruptions through the agent
//! (`audio.session` with `simulate_interruption`) to test a game's handling on a desktop. Only iOS
//! talks to `AVAudioSession`; elsewhere the category is recorded and reported, not applied.

use std::sync::LazyLock;

use regia_app::prelude::*;

use crate::rt_handoff::{SpscRing, TrySlot};

/// Error code of an unknown `[platforms.ios] audio_session` value (spec 140 § 5.1).
pub const MANIFEST_IOS_AUDIO_SESSION: &str = "manifest_ios_audio_session";

/// The `AVAudioSession` category (spec 140 § 6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioSessionCategory {
    /// Mixes with other apps' audio and is silenced by the Silent switch and screen lock: players
    /// keep their own music. The default.
    #[default]
    Ambient,
    /// The system default: stops other apps' audio; silenced by the Silent switch.
    SoloAmbient,
    /// Keeps playing with the Silent switch on.
    Playback,
}

impl AudioSessionCategory {
    /// The `Regia.toml` and agent spelling: `ambient`, `solo_ambient` or `playback`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ambient => "ambient",
            Self::SoloAmbient => "solo_ambient",
            Self::Playback => "playback",
        }
    }

    /// Parses the `Regia.toml` spelling.
    ///
    /// # Errors
    ///
    /// [`MANIFEST_IOS_AUDIO_SESSION`] for an unknown value.
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "ambient" => Ok(Self::Ambient),
            "solo_ambient" => Ok(Self::SoloAmbient),
            "playback" => Ok(Self::Playback),
            _ => Err(MANIFEST_IOS_AUDIO_SESSION),
        }
    }
}

/// One interruption notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioInterruption {
    /// Another audio user took the session (a call, an alarm): the output stops.
    Began,
    /// It is over. `should_resume` is the system's hint; a game restarts its output either way
    /// (its audio is its own, not media the player paused).
    Ended {
        /// The system's `AVAudioSessionInterruptionOptionShouldResume`.
        should_resume: bool,
    },
}

/// What the output must do after a session event ([`AudioSession::on_interruption`],
/// [`AudioSession::on_resumed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    /// Nothing.
    None,
    /// Pause the output (`Audio::suspend_output`).
    PauseOutput,
    /// Reactivate the session, then re-open the output (`Audio::resume_output`), and report the
    /// outcome with [`AudioSession::note_restart`].
    Restart,
}

/// The audio session's configuration and state. Present by default (`AudioPlugin`); insert one
/// with [`AudioSession::new`] before adding the plugin to choose the category.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct AudioSession {
    category: AudioSessionCategory,
    category_applied: bool,
    active: bool,
    interrupted: bool,
    interruption_count: u64,
    restart_pending: bool,
    restarts: u64,
    last_route: Option<String>,
    last_error: Option<String>,
    pending: Vec<AudioInterruption>,
}

impl AudioSession {
    /// A session that will ask for `category`.
    #[must_use]
    pub fn new(category: AudioSessionCategory) -> Self {
        Self {
            category,
            ..Self::default()
        }
    }

    /// The configured category.
    #[must_use]
    pub fn category(&self) -> AudioSessionCategory {
        self.category
    }

    /// The category was applied to the OS session (always `false` off iOS, where there is none).
    #[must_use]
    pub fn category_applied(&self) -> bool {
        self.category_applied
    }

    /// The session is active: output may play (no interruption, the last restart succeeded).
    #[must_use]
    pub fn active(&self) -> bool {
        self.active
    }

    /// An interruption has begun and not ended.
    #[must_use]
    pub fn interrupted(&self) -> bool {
        self.interrupted
    }

    /// Interruptions begun since start.
    #[must_use]
    pub fn interruption_count(&self) -> u64 {
        self.interruption_count
    }

    /// The output still has to be restarted after an interruption ended (it ended while the app
    /// was suspended, or the restart failed); the next `Resumed` does it.
    #[must_use]
    pub fn restart_pending(&self) -> bool {
        self.restart_pending
    }

    /// Successful restarts after an interruption.
    #[must_use]
    pub fn restarts(&self) -> u64 {
        self.restarts
    }

    /// The output route last read (`AVAudioSessionPort` type of the first output, e.g.
    /// `Speaker`, `Headphones`, `BluetoothA2DPOutput`); `None` before the first read and off iOS.
    #[must_use]
    pub fn last_route(&self) -> Option<&str> {
        self.last_route.as_deref()
    }

    /// The last session error (setting the category, reactivating), if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Queues an interruption for the next [`audio_session_update`] (the iOS observer's events
    /// arrive this way, and so do the agent's simulated ones).
    pub fn push_interruption(&mut self, event: AudioInterruption) {
        self.pending.push(event);
    }

    /// Interruptions queued and not yet applied.
    #[must_use]
    pub fn pending_interruptions(&self) -> usize {
        self.pending.len()
    }

    /// Records the outcome of applying the category (`Err` holds the OS error text).
    pub fn note_category_applied(&mut self, outcome: Result<(), String>) {
        match outcome {
            Ok(()) => {
                self.category_applied = true;
                self.active = !self.interrupted;
            }
            Err(error) => {
                self.category_applied = false;
                self.last_error = Some(error);
            }
        }
    }

    /// Records the route read from the OS.
    pub fn note_route(&mut self, route: Option<String>) {
        if route.is_some() {
            self.last_route = route;
        }
    }

    /// The state machine: applies one interruption event. `app_suspended` is true while the
    /// lifecycle has the app suspended (its own resume re-opens the output then).
    pub fn on_interruption(&mut self, event: AudioInterruption, app_suspended: bool) -> SessionAction {
        match event {
            AudioInterruption::Began => {
                if self.interrupted {
                    return SessionAction::None;
                }
                self.interrupted = true;
                self.active = false;
                self.interruption_count += 1;
                SessionAction::PauseOutput
            }
            AudioInterruption::Ended { .. } => {
                if !self.interrupted {
                    // An end without a begin (the begin came before the app started observing).
                    return SessionAction::None;
                }
                self.interrupted = false;
                if app_suspended {
                    self.restart_pending = true;
                    SessionAction::None
                } else {
                    SessionAction::Restart
                }
            }
        }
    }

    /// The lifecycle resumed the app: the output was re-opened (`opened`) by the lifecycle's own
    /// resume, unless an interruption still holds it ([`AudioSession::interrupted`]).
    /// Returns [`SessionAction::Restart`] when a pending restart must reactivate the session first.
    pub fn on_resumed(&mut self) -> SessionAction {
        if self.restart_pending && !self.interrupted {
            SessionAction::Restart
        } else {
            SessionAction::None
        }
    }

    /// Records a restart's outcome (`Err`: the session or the output did not come back; retried
    /// on the next `Resumed`).
    pub fn note_restart(&mut self, outcome: Result<(), String>) {
        match outcome {
            Ok(()) => {
                self.restart_pending = false;
                self.active = true;
                self.restarts += 1;
            }
            Err(error) => {
                self.restart_pending = true;
                self.active = false;
                tracing::warn!(target: "regia_audio", "audio session restart failed (retried at the next resume): {error}");
                self.last_error = Some(error);
            }
        }
    }

    fn take_pending(&mut self) -> Vec<AudioInterruption> {
        std::mem::take(&mut self.pending)
    }
}

/// One observer and its frame consumer share both the pending events and the overflow ring.
struct InterruptionQueue {
    pending: TrySlot<Vec<AudioInterruption>>,
    overflow: SpscRing<AudioInterruption>,
}

impl InterruptionQueue {
    fn new() -> Self {
        Self {
            pending: TrySlot::new(Vec::new()),
            overflow: SpscRing::new(64),
        }
    }

    fn push(&self, event: AudioInterruption) {
        if self.pending.try_with(|events| events.push(event)).is_none() {
            let _ = self.overflow.try_push(event);
        }
    }

    fn take(&self) -> Vec<AudioInterruption> {
        let mut events = self.pending.with(std::mem::take);
        while let Some(event) = self.overflow.try_pop() {
            events.push(event);
        }
        events
    }
}

/// Interruptions the OS observer delivered on its own thread, waiting for the next frame.
static OS_INTERRUPTIONS: LazyLock<InterruptionQueue> = LazyLock::new(InterruptionQueue::new);

/// Locks the interruption queue once and builds the overflow ring, off the audio callback.
pub(crate) fn warm_os_interruptions() {
    LazyLock::force(&OS_INTERRUPTIONS);
}

/// Queues an interruption from an OS observer, from any thread; the next frame's
/// [`audio_session_update`] applies it. The iOS observer calls it; a host with its own platform
/// layer may too.
///
/// The observer try-locks. A busy queue goes onto the overflow ring and counts a miss, so the
/// observer does not wait.
pub fn queue_os_interruption(event: AudioInterruption) {
    OS_INTERRUPTIONS.push(event);
}

/// Applies the session's category to the OS and starts observing interruptions (iOS; a no-op
/// that records nothing elsewhere). Called by `AudioPlugin` before the output opens.
pub(crate) fn configure(session: &mut AudioSession) {
    warm_os_interruptions();
    #[cfg(target_os = "ios")]
    {
        let outcome = apple::apply_category(session.category());
        if let Err(error) = &outcome {
            tracing::warn!(target: "regia_audio", "audio session category {} not applied: {error}", session.category().as_str());
        } else {
            tracing::info!(target: "regia_audio", "audio session category: {}", session.category().as_str());
        }
        session.note_category_applied(outcome);
        apple::observe_interruptions();
        session.note_route(apple::current_route());
    }
    #[cfg(not(target_os = "ios"))]
    {
        // No OS session: the output plays as soon as it opens.
        session.active = !session.interrupted;
    }
}

/// Reactivates the OS session after an interruption (iOS `setActive:YES`; `Ok` elsewhere).
fn reactivate() -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        apple::set_active()
    }
    #[cfg(not(target_os = "ios"))]
    {
        Ok(())
    }
}

/// The current output route (iOS; `None` elsewhere).
fn current_route() -> Option<String> {
    #[cfg(target_os = "ios")]
    {
        apple::current_route()
    }
    #[cfg(not(target_os = "ios"))]
    {
        None
    }
}

/// Runs one [`SessionAction`] on the output and records the outcome in `session`.
///
/// `held`: another output hold is in force (every surface hidden, the activity paused, the output
/// gate's slow-frame pause). A restart then only reactivates the session; the holder re-opens the
/// output when its own hold lifts (an interruption ending releases its hold, not the others).
fn run_action(action: SessionAction, session: &mut AudioSession, audio: &mut crate::Audio, held: bool) {
    match action {
        SessionAction::None => {}
        SessionAction::PauseOutput => {
            tracing::info!(target: "regia_audio", "audio interruption began: output paused");
            // Also cancels a resume a render-out take deferred before this hold began.
            audio.suspend_output();
        }
        SessionAction::Restart if held => {
            let outcome = reactivate();
            if outcome.is_ok() {
                tracing::info!(target: "regia_audio", "audio interruption ended: session reactivated; the output stays paused for its other hold");
            }
            session.note_restart(outcome);
            session.note_route(current_route());
        }
        SessionAction::Restart => {
            let outcome = reactivate().and_then(|()| {
                // A render-out take defers the open to its end (`end_mixdown`): done, not failed.
                if audio.resume_output() || audio.mixdown_active() {
                    Ok(())
                } else {
                    Err("the output did not re-open".to_owned())
                }
            });
            if outcome.is_ok() {
                tracing::info!(target: "regia_audio", "audio interruption ended: session reactivated, output restarted");
            }
            session.note_restart(outcome);
            session.note_route(current_route());
        }
    }
}

/// Applies every queued interruption (the OS observer's, then the session's own) in order.
/// `app_suspended`: an end leaves the output to the lifecycle's next resume. `held`: see
/// `run_action`.
fn apply_queued(
    session: &mut AudioSession,
    mut audio: Option<&mut crate::Audio>,
    app_suspended: bool,
    held: bool,
) {
    let os = OS_INTERRUPTIONS.take();
    if os.is_empty() && session.pending.is_empty() {
        return;
    }
    let mut events = os;
    events.extend(session.take_pending());
    for event in events {
        let action = session.on_interruption(event, app_suspended);
        if let Some(audio) = audio.as_deref_mut() {
            run_action(action, session, audio, held);
        } else if action == SessionAction::Restart {
            session.note_restart(reactivate());
        }
    }
}

/// `PostUpdate` (in `AudioSync`, before the output gate): applies the interruptions the OS
/// observer and the agent queued, in order. An interruption that ends while another hold keeps
/// the output paused (every surface hidden, the activity paused, the gate's slow-frame pause)
/// reactivates the session only; the output re-opens when that hold lifts.
pub fn audio_session_update(
    mut session: Option<ResMut<AudioSession>>,
    mut audio: Option<ResMut<crate::Audio>>,
    lifecycle: Option<Res<regia_platform::AppLifecycle>>,
    hidden: Option<Res<regia_platform::SurfacesHidden>>,
    activity: Option<Res<regia_platform::ActivityState>>,
) {
    let Some(session) = session.as_deref_mut() else {
        return;
    };
    let _span = tracing::debug_span!("audio_session_update").entered();
    let suspended = lifecycle.is_some_and(|l| l.state == regia_platform::LifecycleState::Suspended);
    // The gate's own pause (hidden surfaces or the slow-frame throttle) as of its last run, and
    // this frame's surface state, which the gate reads after this system.
    let held = hidden.is_some_and(|h| h.0)
        || activity.is_some_and(|a| a.paused)
        || audio.as_deref().is_some_and(crate::Audio::gate_held);
    apply_queued(session, audio.as_deref_mut(), suspended, held);
}

/// What [`prepare_resume`] found, for [`finish_resume`].
pub(crate) struct ResumePlan {
    /// The outcome of reactivating the session for a pending restart; `None` when none was due.
    reactivated: Option<Result<(), String>>,
}

/// The lifecycle's `Resumed`, before the output re-opens (`audio_lifecycle`): applies the
/// notifications that arrived while frames were stopped (a call that began meanwhile keeps the
/// output closed), then reactivates the session when a restart is pending, so the session is
/// active before the device stream opens. Returns `None` while an interruption holds the output.
pub(crate) fn prepare_resume(session: &mut AudioSession, audio: &mut crate::Audio) -> Option<ResumePlan> {
    // An end applied here leaves the output to this resume (`app_suspended`): one open, not two.
    apply_queued(session, Some(audio), true, false);
    if session.interrupted() {
        return None;
    }
    let reactivated = (session.on_resumed() == SessionAction::Restart).then(reactivate);
    Some(ResumePlan { reactivated })
}

/// Records a pending restart's outcome after the lifecycle's own resume re-opened the output
/// (`opened`; a render-out take defers the open to its end, which counts as done).
pub(crate) fn finish_resume(session: &mut AudioSession, plan: ResumePlan, opened: bool, deferred: bool) {
    let Some(reactivated) = plan.reactivated else {
        return;
    };
    let outcome = reactivated.and_then(|()| {
        if opened || deferred {
            Ok(())
        } else {
            Err("the output did not re-open".to_owned())
        }
    });
    if outcome.is_ok() {
        tracing::info!(target: "regia_audio", "audio session reactivated at resume after an interruption");
    }
    session.note_restart(outcome);
    session.note_route(current_route());
}

/// Whether an interruption holds the output: no resume path may re-open it.
pub(crate) fn holds_output(session: Option<&AudioSession>) -> bool {
    session.is_some_and(AudioSession::interrupted)
}

// Objective-C calls into AVFAudio and Foundation through the objc2 bindings, which mark them
// `unsafe`; every site states why it is sound (docs/04-conventions.md § 5, ADR-10925).
#[cfg(target_os = "ios")]
#[allow(unsafe_code)]
mod apple {
    //! The `AVAudioSession` calls (spec 140 § 6.4).

    use std::ptr::NonNull;
    use std::sync::Once;

    use block2::RcBlock;
    use objc2_avf_audio::{
        AVAudioSession, AVAudioSessionCategoryAmbient, AVAudioSessionCategoryPlayback,
        AVAudioSessionCategorySoloAmbient, AVAudioSessionInterruptionNotification,
        AVAudioSessionInterruptionOptionKey, AVAudioSessionInterruptionOptions,
        AVAudioSessionInterruptionType, AVAudioSessionInterruptionTypeKey,
    };
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSNumber, NSString};

    use super::{AudioInterruption, AudioSessionCategory};

    /// Sets the category on the shared session and activates it.
    pub(super) fn apply_category(category: AudioSessionCategory) -> Result<(), String> {
        // SAFETY: the category constants are `NSString` statics AVFAudio exports; reading one is
        // a load of a pointer the framework initialised.
        let name = unsafe {
            match category {
                AudioSessionCategory::Ambient => AVAudioSessionCategoryAmbient,
                AudioSessionCategory::SoloAmbient => AVAudioSessionCategorySoloAmbient,
                AudioSessionCategory::Playback => AVAudioSessionCategoryPlayback,
            }
        }
        .ok_or_else(|| "the category constant is missing".to_owned())?;
        // SAFETY: `sharedInstance` returns the process's session object, kept alive by `Retained`.
        let session = unsafe { AVAudioSession::sharedInstance() };
        // SAFETY: `setCategory:error:` on the live session with a category constant read above.
        unsafe { session.setCategory_error(name) }.map_err(|e| e.localizedDescription().to_string())?;
        set_active()
    }

    /// `setActive:YES` on the shared session.
    pub(super) fn set_active() -> Result<(), String> {
        // SAFETY: `sharedInstance` returns the process's session object, kept alive by `Retained`.
        let session = unsafe { AVAudioSession::sharedInstance() };
        // SAFETY: `setActive:error:` on the live session; no pointers are passed.
        unsafe { session.setActive_error(true) }.map_err(|e| e.localizedDescription().to_string())
    }

    /// The port type of the first output of the current route.
    pub(super) fn current_route() -> Option<String> {
        // SAFETY: property reads on the shared session and its route objects.
        unsafe {
            let route = AVAudioSession::sharedInstance().currentRoute();
            let outputs = route.outputs();
            outputs.to_vec().first().map(|port| port.portType().to_string())
        }
    }

    /// The number under `key` in a notification's `userInfo`.
    fn user_info_number(notification: &NSNotification, key: Option<&NSString>) -> Option<usize> {
        let info = notification.userInfo()?;
        let value = info.objectForKey(key?)?;
        Some(value.downcast::<NSNumber>().ok()?.unsignedIntegerValue())
    }

    /// Observes `AVAudioSessionInterruptionNotification` for the life of the process; events go
    /// to the frame through `queue_os_interruption`. Registered once.
    pub(super) fn observe_interruptions() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let block = RcBlock::new(|notification: NonNull<NSNotification>| {
                // SAFETY: the center passes a valid notification for the duration of the call.
                let notification = unsafe { notification.as_ref() };
                // SAFETY: AVFAudio's key constants (see `apply_category`).
                let (type_key, option_key) =
                    unsafe { (AVAudioSessionInterruptionTypeKey, AVAudioSessionInterruptionOptionKey) };
                let Some(kind) = user_info_number(notification, type_key) else {
                    return;
                };
                let event = if AVAudioSessionInterruptionType(kind) == AVAudioSessionInterruptionType::Began {
                    AudioInterruption::Began
                } else {
                    let options =
                        AVAudioSessionInterruptionOptions(user_info_number(notification, option_key).unwrap_or(0));
                    AudioInterruption::Ended {
                        should_resume: options.contains(AVAudioSessionInterruptionOptions::ShouldResume),
                    }
                };
                super::queue_os_interruption(event);
            });
            // SAFETY: the notification name is AVFAudio's constant.
            let Some(name) = (unsafe { AVAudioSessionInterruptionNotification }) else {
                tracing::warn!(target: "regia_audio", "AVAudioSessionInterruptionNotification missing: interruptions are not observed");
                return;
            };
            let center = NSNotificationCenter::defaultCenter();
            // SAFETY: the block lives as long as the center keeps it (it copies it); the observer
            // token is kept for the life of the process (never removed).
            let observer = unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) };
            std::mem::forget(observer);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AudioInterruption::*;

    fn review_app() -> App {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(16),
        ));
        app.insert_resource(crate::AudioSettings {
            headless: true,
            ..Default::default()
        });
        app.init_resource::<regia_platform::AppLifecycle>();
        app.add_message::<regia_platform::LifecycleEvent>();
        app.add_plugins(crate::AudioPlugin);
        regia_platform::apply_transition(&mut app, regia_platform::LifecycleEvent::Resumed);
        app.update();
        app
    }

    /// A notification can arrive while frames are stopped. The first lifecycle resume must
    /// respect that queued begin before opening a stream, rather than waiting for PostUpdate.
    #[test]
    fn review_queued_interruption_holds_output_during_lifecycle_resume() {
        let mut app = review_app();
        regia_platform::apply_transition(&mut app, regia_platform::LifecycleEvent::Suspended);
        let resumes = app.world().resource::<crate::Audio>().resume_count();
        app.world_mut()
            .resource_mut::<AudioSession>()
            .push_interruption(Began);

        regia_platform::apply_transition(&mut app, regia_platform::LifecycleEvent::Resumed);

        let audio = app.world().resource::<crate::Audio>();
        assert_eq!(
            audio.resume_count(),
            resumes,
            "queued interruption must prevent opening the output"
        );
        assert!(audio.output_suspended());
    }

    /// Ending an interruption releases only its own hold. An already-hidden window still
    /// owns a suspend, even when the output gate has no new hidden/visible edge this frame.
    #[test]
    fn review_interruption_end_preserves_the_hidden_surface_hold() {
        let mut app = review_app();
        app.insert_resource(regia_platform::SurfacesHidden(true));
        app.update();
        assert!(app.world().resource::<crate::Audio>().output_suspended());
        app.world_mut()
            .resource_mut::<AudioSession>()
            .push_interruption(Began);
        app.update();
        let resumes = app.world().resource::<crate::Audio>().resume_count();
        app.world_mut()
            .resource_mut::<AudioSession>()
            .push_interruption(Ended { should_resume: true });
        app.update();

        let audio = app.world().resource::<crate::Audio>();
        assert_eq!(
            audio.resume_count(),
            resumes,
            "the hidden-surface hold still applies"
        );
        assert!(audio.output_suspended());
    }

    /// A resume deferred by a render-out take predates a later interruption. Finishing the take
    /// must not apply that obsolete request while the new interruption still holds the output.
    #[test]
    fn review_deferred_mixdown_resume_respects_a_new_interruption() {
        let mut app = review_app();
        regia_platform::apply_transition(&mut app, regia_platform::LifecycleEvent::Suspended);
        assert!(
            app.world_mut()
                .resource_mut::<crate::Audio>()
                .begin_mixdown(&crate::MixdownSettings::default())
                .is_ok()
        );
        regia_platform::apply_transition(&mut app, regia_platform::LifecycleEvent::Resumed);
        assert!(app.world().resource::<crate::Audio>().output_suspended());
        app.world_mut()
            .resource_mut::<AudioSession>()
            .push_interruption(Began);
        app.update();
        assert!(app.world().resource::<AudioSession>().interrupted());
        let resumes = app.world().resource::<crate::Audio>().resume_count();

        assert!(app.world_mut().resource_mut::<crate::Audio>().end_mixdown());

        let audio = app.world().resource::<crate::Audio>();
        assert_eq!(
            audio.resume_count(),
            resumes,
            "the interruption supersedes the deferred resume"
        );
        assert!(audio.output_suspended());
    }

    #[test]
    fn categories_round_trip_and_unknown_values_are_refused() {
        for c in [
            AudioSessionCategory::Ambient,
            AudioSessionCategory::SoloAmbient,
            AudioSessionCategory::Playback,
        ] {
            assert_eq!(AudioSessionCategory::parse(c.as_str()), Ok(c));
        }
        for bad in ["Ambient", "soloAmbient", "play_and_record", ""] {
            assert_eq!(
                AudioSessionCategory::parse(bad),
                Err(MANIFEST_IOS_AUDIO_SESSION),
                "{bad:?}"
            );
        }
        assert_eq!(AudioSessionCategory::default(), AudioSessionCategory::Ambient);
        assert_eq!(AudioSession::default().category(), AudioSessionCategory::Ambient);
    }

    /// IOS-14 (Linux half): began pauses once, ended restarts once, repeats and an end without a
    /// begin do nothing, and every begin is counted.
    #[test]
    fn interruptions_pause_then_restart() {
        let mut s = AudioSession::new(AudioSessionCategory::Playback);
        s.note_category_applied(Ok(()));
        assert!(s.active() && s.category_applied());
        assert_eq!(
            s.on_interruption(Ended { should_resume: true }, false),
            SessionAction::None
        );
        assert_eq!(s.on_interruption(Began, false), SessionAction::PauseOutput);
        assert!(s.interrupted() && !s.active());
        assert_eq!(
            s.on_interruption(Began, false),
            SessionAction::None,
            "a repeated begin"
        );
        assert_eq!(s.interruption_count(), 1);
        assert_eq!(
            s.on_interruption(Ended { should_resume: false }, false),
            SessionAction::Restart
        );
        assert!(!s.interrupted());
        s.note_restart(Ok(()));
        assert!(s.active() && !s.restart_pending());
        assert_eq!((s.restarts(), s.interruption_count()), (1, 1));
        assert_eq!(s.on_resumed(), SessionAction::None, "nothing pending");
    }

    /// An interruption that ends while the app is suspended, or whose restart fails, restarts at
    /// the next `Resumed`; a resume during an interruption restarts nothing.
    #[test]
    fn a_missed_restart_waits_for_the_next_resume() {
        let mut s = AudioSession::default();
        s.on_interruption(Began, false);
        assert_eq!(s.on_resumed(), SessionAction::None, "still interrupted");
        assert_eq!(
            s.on_interruption(Ended { should_resume: true }, true),
            SessionAction::None
        );
        assert!(s.restart_pending());
        assert_eq!(s.on_resumed(), SessionAction::Restart);
        s.note_restart(Err("no route".into()));
        assert!(s.restart_pending() && !s.active());
        assert_eq!(s.last_error(), Some("no route"));
        assert_eq!(
            s.on_resumed(),
            SessionAction::Restart,
            "retried at the next resume"
        );
        s.note_restart(Ok(()));
        assert!(!s.restart_pending() && s.active());
        assert_eq!(s.interruption_count(), 1);
    }

    /// The whole path through the systems: a queued interruption pauses the `Audio` output, a
    /// lifecycle resume during it leaves it paused, and the end re-opens it.
    #[test]
    fn the_systems_pause_and_restart_the_output() {
        use regia_platform::LifecycleEvent;
        let mut app = App::new();
        app.insert_resource(crate::AudioSettings {
            headless: true,
            ..Default::default()
        });
        app.init_resource::<regia_platform::AppLifecycle>();
        app.add_message::<LifecycleEvent>();
        app.add_plugins(crate::AudioPlugin);
        let suspended = |app: &App| app.world().resource::<crate::Audio>().output_suspended();
        app.update();
        assert!(!suspended(&app));
        app.world_mut()
            .resource_mut::<AudioSession>()
            .push_interruption(Began);
        app.update();
        assert!(suspended(&app), "began: output paused");
        assert_eq!(app.world().resource::<AudioSession>().interruption_count(), 1);
        app.update();
        assert!(suspended(&app), "nothing re-opens it while interrupted");
        regia_platform::apply_transition(&mut app, LifecycleEvent::Suspended);
        regia_platform::apply_transition(&mut app, LifecycleEvent::Resumed);
        app.update();
        assert!(
            suspended(&app),
            "a lifecycle resume during the interruption keeps it paused"
        );
        app.world_mut()
            .resource_mut::<AudioSession>()
            .push_interruption(Ended { should_resume: true });
        app.update();
        let session = app.world().resource::<AudioSession>();
        assert!(!session.interrupted() && session.active(), "{session:?}");
        assert_eq!(session.restarts(), 1);
        assert!(!suspended(&app), "ended: output re-opened");
    }

    #[test]
    fn queue_returns_while_the_interruption_mutex_is_held() {
        // Every app update drains the process queue. Give this observer its own consumer.
        let queue = InterruptionQueue::new();
        let guard = queue.pending.lock();
        let before = crate::rt_handoff::rt_stats();
        queue.push(Began);
        let after = crate::rt_handoff::rt_stats();
        assert!(after.misses > before.misses);
        assert!(after.fades > before.fades);
        drop(guard);
        let pending = queue.take();
        assert!(pending.contains(&Began));
        assert_eq!(pending.len(), 1);
        assert!(queue.take().is_empty());
    }

    #[test]
    fn queue_returns_while_another_thread_holds_the_interruption_mutex() {
        let queue = std::sync::Arc::new(InterruptionQueue::new());
        let holder_queue = std::sync::Arc::clone(&queue);
        let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered_holder = std::sync::Arc::clone(&entered);
        let release_holder = std::sync::Arc::clone(&release);
        let holder = std::thread::spawn(move || {
            let guard = holder_queue.pending.lock();
            entered_holder.store(true, std::sync::atomic::Ordering::Release);
            while !release_holder.load(std::sync::atomic::Ordering::Acquire) {
                std::hint::spin_loop();
            }
            drop(guard);
        });
        while !entered.load(std::sync::atomic::Ordering::Acquire) {
            std::hint::spin_loop();
        }
        queue.push(Ended { should_resume: true });
        release.store(true, std::sync::atomic::Ordering::Release);
        holder.join().expect("holder thread");
        let pending = queue.take();
        assert!(pending.contains(&Ended { should_resume: true }));
        assert_eq!(pending.len(), 1);
        assert!(queue.take().is_empty());
    }
}
