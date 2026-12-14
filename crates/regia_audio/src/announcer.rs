// SPDX-License-Identifier: MPL-2.0
//! Announcer helpers: per-line rotation without repeats, priority pre-emption and ducking
//! (`docs/specs/16-audio.md` § 3a).
//!
//! Pure decision logic ([`Announcer`]); the winner is handed back to [`crate::Audio`] which
//! starts the sound on the Voice bus, counts it under the `"Announcer"` activity key (so the
//! duck rules engage) and owns the playing handle.

use std::collections::{HashMap, VecDeque};

use regia_core::math::Rng;

/// Priority class of a voice line. Higher pre-empts lower; at most one `Low` line is ever queued.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnnouncePriority {
    /// flavour lines; dropped unless the announcer is idle, never queued behind more than one.
    #[default]
    Low,
    /// ordinary callouts.
    Normal,
    /// important lines; pre-empt `Low`/`Normal`.
    High,
    /// match-critical lines; pre-empt everything.
    Critical,
}

/// The outcome of an `announce` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnounceOutcome {
    /// The line started now.
    Started,
    /// The line started now and pre-empted the line that was playing.
    Preempted,
    /// The line was queued (only ever one `Low` line).
    Queued,
    /// The announcer is busy with something at least as important; the line is dropped.
    Rejected,
}

/// A line waiting for the voice channel.
///
/// `line_id` is the variation the caller already chose. `None` means rotation picks when the
/// channel frees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedLine {
    /// Bank id.
    pub bank: String,
    /// Variation index, when the caller named one.
    pub line_id: Option<u32>,
}

/// One bank of interchangeable lines for an id (`"first_blood"`, `"double_kill"`).
pub struct AnnouncerBank {
    /// The interchangeable sounds.
    pub sounds: Vec<crate::sound::SoundAsset>,
    /// Priority of every line in this bank.
    pub priority: AnnouncePriority,
    last: VecDeque<usize>,
}

impl AnnouncerBank {
    /// A bank of `sounds` at `priority`.
    pub fn new(sounds: Vec<crate::sound::SoundAsset>, priority: AnnouncePriority) -> Self {
        Self {
            sounds,
            priority,
            last: VecDeque::new(),
        }
    }

    /// Picks the next variation without repeating any of the last 2 picks (or the bank size − 1,
    /// whichever is smaller).
    pub fn pick(&mut self, rng: &mut Rng) -> Option<usize> {
        let len = self.sounds.len();
        if len == 0 {
            return None;
        }
        let window = self.last.len().min(len.saturating_sub(1));
        // The most recent picks are the forbidden ones (the deque is oldest first).
        let forbidden: Vec<usize> = self.last.iter().rev().copied().take(window).collect();
        let candidates: Vec<usize> = (0..len).filter(|i| !forbidden.contains(i)).collect();
        let index = if candidates.len() == 1 {
            candidates[0]
        } else {
            candidates[((rng.f32() * candidates.len() as f32) as usize).min(candidates.len() - 1)]
        };
        self.remember(index);
        Some(index)
    }

    /// Whether `line_id` names a clip in this bank.
    #[must_use]
    pub fn has_line(&self, line_id: u32) -> bool {
        usize::try_from(line_id).is_ok_and(|index| index < self.sounds.len())
    }

    /// The clip at `line_id`, recorded in the no-repeat window so a later rotation does not
    /// draw it again at once. `None` when the index is outside the bank.
    pub fn take_line(&mut self, line_id: u32) -> Option<usize> {
        let index = usize::try_from(line_id).ok()?;
        if index >= self.sounds.len() {
            return None;
        }
        self.remember(index);
        Some(index)
    }

    fn remember(&mut self, index: usize) {
        self.last.push_back(index);
        const NO_REPEAT: usize = 2;
        while self.last.len() > NO_REPEAT {
            self.last.pop_front();
        }
    }
}

/// Pure announcer state: bank priorities, the current line, the single low-priority queue slot.
/// The banks themselves (sounds + rotation) live with [`crate::Audio`], which needs to hand
/// their assets to the mixer.
pub struct Announcer {
    priorities: HashMap<String, AnnouncePriority>,
    /// id of the bank currently playing.
    current: Option<String>,
    /// priority of the current line.
    current_priority: AnnouncePriority,
    /// the single queued low-priority line.
    queued_low: Option<QueuedLine>,
    /// Variation index of the line that is playing, when one was recorded.
    playing_index: Option<u32>,
    /// True while a line is playing (cleared by `note_finished`).
    active: bool,
    now: f64,
    gap_until: f64,
    minimum_gap: std::time::Duration,
    cooldowns: HashMap<String, std::time::Duration>,
    last_started: HashMap<String, f64>,
}

impl Announcer {
    /// An announcer with no banks.
    pub fn new() -> Self {
        Self {
            priorities: HashMap::new(),
            current: None,
            current_priority: AnnouncePriority::Low,
            queued_low: None,
            playing_index: None,
            active: false,
            now: 0.0,
            gap_until: 0.0,
            minimum_gap: std::time::Duration::ZERO,
            cooldowns: HashMap::new(),
            last_started: HashMap::new(),
        }
    }

    /// Advances pacing by engine time. Invalid or nonpositive steps have no effect.
    pub fn advance(&mut self, dt: f64) {
        if dt.is_finite() && dt > 0.0 {
            self.now = (self.now + dt).min(f64::MAX);
        }
    }

    /// Sets the cooldown of a logical line (bank); interchangeable variations share it.
    /// Measured from successful playback start; zero disables it.
    pub fn set_line_cooldown(&mut self, id: &str, cooldown: std::time::Duration) {
        self.cooldowns.insert(id.to_owned(), cooldown);
    }

    /// The cooldown configured for a logical line, zero by default.
    pub fn line_cooldown(&self, id: &str) -> std::time::Duration {
        self.cooldowns.get(id).copied().unwrap_or_default()
    }

    /// Sets the silence after a line finishes. Priority pre-emption of an active line remains
    /// immediate. Queued lines wait for this gap and are rechecked against cooldowns.
    pub fn set_minimum_gap(&mut self, gap: std::time::Duration) {
        self.minimum_gap = gap;
    }

    /// The configured silence between completed lines, zero by default.
    pub fn minimum_gap(&self) -> std::time::Duration {
        self.minimum_gap
    }

    /// Seconds until the current inter-line silence ends.
    pub fn gap_remaining(&self) -> f64 {
        (self.gap_until - self.now).max(0.0)
    }

    fn cooling(&self, id: &str) -> bool {
        self.last_started
            .get(id)
            .is_some_and(|last| self.now - last < self.line_cooldown(id).as_secs_f64())
    }

    /// Releases a queued line only while idle, after the gap and its cooldown have elapsed.
    pub fn take_ready_queued(&mut self) -> Option<QueuedLine> {
        if self.active
            || self.now < self.gap_until
            || self.queued_low.as_ref().is_some_and(|q| self.cooling(&q.bank))
        {
            return None;
        }
        self.queued_low.take()
    }

    /// Records the priority of a bank (called when the bank is registered).
    pub fn set_bank_priority(&mut self, id: &str, priority: AnnouncePriority) {
        self.priorities.insert(id.to_string(), priority);
    }

    /// The priority a bank was registered with.
    pub fn bank_priority(&self, id: &str) -> Option<AnnouncePriority> {
        self.priorities.get(id).copied()
    }

    /// Decides what an `announce(id)` call should do. Does not start anything: the caller
    /// executes the decision and reports back through [`Announcer::note_started`] /
    /// [`Announcer::note_finished`].
    pub fn decide(&self, id: &str) -> AnnounceOutcome {
        let Some(&priority) = self.priorities.get(id) else {
            return AnnounceOutcome::Rejected;
        };
        if self.current.as_deref() == Some(id)
            || self.queued() == Some(id)
            || self.cooling(id)
            || (!self.active && (self.now < self.gap_until || self.queued_low.is_some()))
        {
            return AnnounceOutcome::Rejected;
        }
        match self.current.as_deref() {
            None => AnnounceOutcome::Started,
            Some(current_id) => {
                if priority > self.current_priority {
                    AnnounceOutcome::Preempted
                } else if priority == AnnouncePriority::Low && self.queued_low.is_none() {
                    let current_is_low = self.current_priority == AnnouncePriority::Low;
                    if current_is_low && current_id == id {
                        AnnounceOutcome::Rejected
                    } else {
                        AnnounceOutcome::Queued
                    }
                } else {
                    AnnounceOutcome::Rejected
                }
            }
        }
    }

    /// The caller executed a `Started`/`Preempted` decision. Rotation did not record an index.
    pub fn note_started(&mut self, id: &str) {
        self.note_started_line(id, None);
    }

    /// The caller executed a `Started`/`Preempted` decision.
    ///
    /// `line_id` is the variation that started: the caller's index, or the index rotation
    /// drew. `None` when the caller did not record one.
    pub fn note_started_line(&mut self, id: &str, line_id: Option<u32>) {
        self.last_started.insert(id.to_owned(), self.now);
        self.current = Some(id.to_string());
        self.active = true;
        self.playing_index = line_id;
        if let Some(priority) = self.priorities.get(id) {
            self.current_priority = *priority;
        }
    }

    /// The current line finished (or was pre-empted away). Returns a queued low-priority line
    /// only when its gap and cooldown have elapsed. Otherwise it stays queued; advance time and
    /// call [`Self::take_ready_queued`]. The queued [`QueuedLine::line_id`] is kept.
    pub fn note_finished(&mut self) -> Option<QueuedLine> {
        if self.active {
            self.gap_until = self.now + self.minimum_gap.as_secs_f64();
        }
        self.current = None;
        self.active = false;
        self.playing_index = None;
        self.take_ready_queued()
    }

    /// True while a line is playing (drives the `"Announcer"` ducking activity).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// The id of the playing line.
    pub fn current_line(&self) -> Option<&str> {
        self.current.as_deref()
    }

    /// The playing bank and the variation index that started, when one was recorded.
    #[must_use]
    pub fn playing_line(&self) -> Option<(&str, u32)> {
        let id = self.current.as_deref()?;
        let index = self.playing_index?;
        Some((id, index))
    }

    /// The queued low-priority line's bank id.
    pub fn queued(&self) -> Option<&str> {
        self.queued_low.as_ref().map(|queued| queued.bank.as_str())
    }

    /// Records a queued line whose variation rotation will pick (called by the Audio facade
    /// after `decide` returned `Queued`).
    pub fn note_queued(&mut self, id: &str) {
        self.note_queued_line(id, None);
    }

    /// Records a queued line. `line_id` is played as that clip when the channel frees.
    pub fn note_queued_line(&mut self, id: &str, line_id: Option<u32>) {
        self.queued_low = Some(QueuedLine {
            bank: id.to_string(),
            line_id,
        });
    }
}

impl Default for Announcer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::SoundClip;
    use crate::sound::SoundAsset;

    fn sound() -> SoundAsset {
        let clip = SoundClip::new(vec![0.3; 4_800], 48_000).expect("clip");
        SoundAsset::from_clip(&clip)
    }

    fn bank(n: usize, priority: AnnouncePriority) -> AnnouncerBank {
        AnnouncerBank::new((0..n).map(|_| sound()).collect(), priority)
    }

    #[test]
    fn rotation_never_repeats_the_last_two_of_five() {
        let mut lines = bank(5, AnnouncePriority::Normal);
        let mut rng = Rng::new(99);
        let mut seen = [0usize; 5];
        let mut history: Vec<usize> = Vec::new();
        for _ in 0..1_000 {
            let pick = lines.pick(&mut rng).expect("non-empty bank");
            if history.len() >= 2 {
                assert_ne!(pick, history[history.len() - 1]);
                assert_ne!(pick, history[history.len() - 2]);
            }
            seen[pick] += 1;
            history.push(pick);
        }
        assert!(seen.iter().all(|&c| c > 50), "all variations rotate: {seen:?}");
    }

    #[test]
    fn empty_bank_picks_nothing() {
        let mut lines = bank(0, AnnouncePriority::Normal);
        let mut rng = Rng::new(1);
        assert!(lines.pick(&mut rng).is_none());
    }

    #[test]
    fn higher_priority_pre_empts_lower() {
        let mut announcer = Announcer::new();
        announcer.set_bank_priority("flavour", AnnouncePriority::Low);
        announcer.set_bank_priority("kill", AnnouncePriority::Normal);
        announcer.set_bank_priority("match_point", AnnouncePriority::Critical);

        assert_eq!(announcer.decide("flavour"), AnnounceOutcome::Started);
        announcer.note_started("flavour");

        // Low does not pre-empt low; it queues (one slot).
        assert_eq!(announcer.decide("kill"), AnnounceOutcome::Preempted);
        announcer.note_started("kill");

        assert_eq!(announcer.decide("match_point"), AnnounceOutcome::Preempted);
        announcer.note_started("match_point");

        // Equal priority while playing is rejected.
        assert_eq!(announcer.decide("match_point"), AnnounceOutcome::Rejected);
        assert!(announcer.is_active());
    }

    #[test]
    fn at_most_one_low_line_is_queued() {
        let mut announcer = Announcer::new();
        announcer.set_bank_priority("a", AnnouncePriority::Low);
        announcer.set_bank_priority("b", AnnouncePriority::Low);
        announcer.set_bank_priority("callout", AnnouncePriority::High);

        assert_eq!(announcer.decide("callout"), AnnounceOutcome::Started);
        announcer.note_started("callout");

        assert_eq!(announcer.decide("a"), AnnounceOutcome::Queued);
        announcer.note_queued("a");
        // Second low line while one is queued: rejected.
        assert_eq!(announcer.decide("b"), AnnounceOutcome::Rejected);

        // When the current line finishes, the queued line starts.
        let next = announcer.note_finished().expect("queued line");
        assert_eq!(next.bank, "a");
        assert_eq!(next.line_id, None);
        assert!(!announcer.is_active(), "ducking releases between lines");
        announcer.note_started("a");
        // While the low line plays, another low line queues again.
        assert_eq!(announcer.decide("b"), AnnounceOutcome::Queued);
        announcer.note_queued("b");
        assert_eq!(
            announcer.note_finished().map(|queued| queued.bank),
            Some("b".to_string())
        );
        // Nothing queued now.
        assert!(announcer.note_finished().is_none());
    }

    #[test]
    fn a_named_line_is_remembered_and_a_queued_index_is_kept() {
        let mut lines = bank(4, AnnouncePriority::Normal);
        assert!(lines.take_line(2).is_some());
        assert!(!lines.has_line(4));
        assert!(lines.take_line(9).is_none());
        let mut rng = Rng::new(3);
        let next = lines.pick(&mut rng).expect("pick");
        assert_ne!(next, 2, "rotation skips the line the caller just took");

        let mut announcer = Announcer::new();
        announcer.set_bank_priority("aside", AnnouncePriority::Low);
        announcer.set_bank_priority("callout", AnnouncePriority::High);
        announcer.note_started_line("callout", Some(1));
        assert_eq!(announcer.playing_line(), Some(("callout", 1)));
        assert_eq!(announcer.decide("aside"), AnnounceOutcome::Queued);
        announcer.note_queued_line("aside", Some(3));
        let queued = announcer.note_finished().expect("queued");
        assert_eq!(queued.bank, "aside");
        assert_eq!(queued.line_id, Some(3));
        assert!(announcer.playing_line().is_none());
    }

    #[test]
    fn unknown_ids_are_rejected() {
        let announcer = Announcer::new();
        assert_eq!(announcer.decide("ghost"), AnnounceOutcome::Rejected);
    }
}
