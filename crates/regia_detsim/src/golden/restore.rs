// SPDX-License-Identifier: MPL-2.0

//! Restore-and-continue: the check that [`DetScenario::hash_state`] covers every word a later tick
//! reads.
//!
//! A per-tick hash only sees the fields a scenario feeds it. A field left out (a sleep timer, a
//! warm-start impulse, a contact id) can differ between two targets while every tick hash agrees,
//! until it changes something that is hashed, possibly thousands of ticks later or never inside the
//! golden's run. [`check_restore`] closes that gap. It runs the scenario to a tick `k`, reads the
//! logged fields of `hash_state`, and writes them into a fresh instance that was only
//! [`DetScenario::reset`]. Then it steps both on, and every later tick hash must agree. A field
//! that a tick reads but `hash_state` leaves out keeps its reset value in the restored instance,
//! so the two runs part at the first tick that reads it.
//!
//! The restored state is "the reset for the same [`DetRun`] plus the hashed fields". Data that
//! `reset` derives from the seed and no tick changes (masses, radii, tuning tables) does not have
//! to be hashed. Anything a tick writes and a later tick reads does.
//!
//! [`FieldReader`] mirrors [`StateHasher`]: a [`DetScenario::restore_state`] reads the fields in
//! the order `hash_state` wrote them, under the same names, and [`check_restore`] fails if a name
//! differs or a field is left unread.

use std::fmt;

use super::{DetRun, DetScenario, FieldDiff, FieldValue, StateHasher, diff_fields};

/// Reads back the fields a logging [`StateHasher`] kept, in the order they were hashed.
///
/// Every read names the field it expects; [`StateHasher::item`] scoping is mirrored by
/// [`FieldReader::item`]. The first mismatch is kept, later reads return zero bits, and
/// [`FieldReader::finish`] reports it.
#[derive(Debug, Clone)]
pub struct FieldReader<'a> {
    fields: &'a [FieldValue],
    next: usize,
    item: Option<(&'static str, u32)>,
    error: Option<String>,
}

impl<'a> FieldReader<'a> {
    /// A reader over `fields` (from [`StateHasher::into_fields`]).
    pub fn new(fields: &'a [FieldValue]) -> Self {
        FieldReader {
            fields,
            next: 0,
            item: None,
            error: None,
        }
    }

    /// Enter item `index` of kind `kind`, as [`StateHasher::item`] did. No field is consumed.
    pub fn item(&mut self, kind: &'static str, index: u32) {
        self.item = Some((kind, index));
    }

    /// Whether the next field is `name` in the current item scope (for a list whose length is not
    /// hashed, such as the per-tick contact list).
    pub fn next_is(&self, name: &str) -> bool {
        self.fields
            .get(self.next)
            .is_some_and(|f| f.name == self.scoped(name))
    }

    /// Read an `f32` hashed with [`StateHasher::f32`] (a NaN comes back as the folded pattern).
    pub fn f32(&mut self, name: &'static str) -> f32 {
        f32::from_bits(self.bits(name) as u32)
    }

    /// Read an `f64` hashed with [`StateHasher::f64`].
    pub fn f64(&mut self, name: &'static str) -> f64 {
        f64::from_bits(self.bits(name))
    }

    /// Read a `u32`.
    pub fn u32(&mut self, name: &'static str) -> u32 {
        self.bits(name) as u32
    }

    /// Read an `i32`.
    pub fn i32(&mut self, name: &'static str) -> i32 {
        self.bits(name) as u32 as i32
    }

    /// Read a `u64`.
    pub fn u64(&mut self, name: &'static str) -> u64 {
        self.bits(name)
    }

    /// Read a `bool`.
    pub fn bool(&mut self, name: &'static str) -> bool {
        self.bits(name) != 0
    }

    /// `Ok` when every field was read under its own name; otherwise the first problem.
    pub fn finish(self) -> Result<(), String> {
        if let Some(e) = self.error {
            return Err(e);
        }
        match self.fields.get(self.next) {
            Some(f) => Err(format!(
                "field `{}` (and {} after it) was hashed but not restored",
                f.name,
                self.fields.len() - self.next - 1
            )),
            None => Ok(()),
        }
    }

    fn scoped(&self, name: &str) -> String {
        match self.item {
            Some((kind, index)) => format!("{kind}[{index}].{name}"),
            None => name.to_string(),
        }
    }

    fn bits(&mut self, name: &'static str) -> u64 {
        if self.error.is_some() {
            return 0;
        }
        let want = self.scoped(name);
        match self.fields.get(self.next) {
            Some(f) if f.name == want => {
                self.next += 1;
                f.bits
            }
            Some(f) => {
                self.error = Some(format!(
                    "restore read `{want}` where hash_state wrote `{}`",
                    f.name
                ));
                0
            }
            None => {
                self.error = Some(format!("restore read `{want}` past the last hashed field"));
                0
            }
        }
    }
}

/// Why a restore-and-continue check failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreError {
    /// The scenario has no [`DetScenario::restore_state`].
    Unsupported(String),
    /// A restore tick is not inside the run.
    BadTick {
        /// The scenario.
        scenario: String,
        /// The requested tick.
        tick: u32,
        /// The run's tick count.
        ticks: u32,
    },
    /// `restore_state` and `hash_state` disagree on the fields (a name, the order or the count).
    Read {
        /// The scenario.
        scenario: String,
        /// The tick whose state was restored.
        restored_at: u32,
        /// What differed.
        message: String,
    },
    /// The restored instance parted from the uninterrupted run: some state a tick reads is not
    /// hashed (or not restored).
    Diverged {
        /// The scenario.
        scenario: String,
        /// The tick whose state was restored.
        restored_at: u32,
        /// The first tick whose hash differs (`restored_at` itself if the restore did not
        /// reproduce the hash).
        tick: u32,
        /// The hashed fields that differ at `tick`.
        fields: Vec<FieldDiff>,
    },
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RestoreError::Unsupported(s) => write!(f, "scenario `{s}` has no restore_state"),
            RestoreError::BadTick {
                scenario,
                tick,
                ticks,
            } => write!(
                f,
                "scenario `{scenario}`: restore tick {tick} is outside the {ticks}-tick run"
            ),
            RestoreError::Read {
                scenario,
                restored_at,
                message,
            } => write!(
                f,
                "scenario `{scenario}` restored at tick {restored_at}: {message}"
            ),
            RestoreError::Diverged {
                scenario,
                restored_at,
                tick,
                fields,
            } => {
                write!(
                    f,
                    "scenario `{scenario}` restored at tick {restored_at} diverged at tick {tick}: \
                     a field a later tick reads is not hashed"
                )?;
                for d in fields {
                    write!(f, "; {}", d.name)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for RestoreError {}

/// Restore-and-continue at each tick of `at`: run a scenario from `make` to tick `k`, restore its
/// hashed fields into a second fresh instance (reset for the same `run`), step both to the end of
/// the run, and require equal hashes at `k` and every tick after it.
///
/// Passing means the fields [`DetScenario::hash_state`] feeds, plus the reset, are the whole state
/// that later ticks read, at least for the ticks checked. Pick ticks where the state is busy
/// (bodies asleep, contacts cached, timers running).
pub fn check_restore(
    make: &dyn Fn() -> Box<dyn DetScenario>,
    run: &DetRun,
    at: &[u32],
) -> Result<(), RestoreError> {
    crate::fpu::ensure_default_fp_env();
    for &k in at {
        let mut full = make();
        let scenario = full.name().to_string();
        if k >= run.ticks {
            return Err(RestoreError::BadTick {
                scenario,
                tick: k,
                ticks: run.ticks,
            });
        }
        full.reset(run);
        for t in 0..=k {
            full.step(t);
        }
        let snapshot = logged(full.as_ref());

        let mut restored = make();
        restored.reset(run);
        let mut reader = FieldReader::new(&snapshot);
        if !restored.restore_state(&mut reader) {
            return Err(RestoreError::Unsupported(scenario));
        }
        reader.finish().map_err(|message| RestoreError::Read {
            scenario: scenario.clone(),
            restored_at: k,
            message,
        })?;

        for t in k..run.ticks {
            if t > k {
                full.step(t);
                restored.step(t);
            }
            if hash(full.as_ref()) != hash(restored.as_ref()) {
                return Err(RestoreError::Diverged {
                    scenario,
                    restored_at: k,
                    tick: t,
                    fields: diff_fields(&logged(full.as_ref()), &logged(restored.as_ref())),
                });
            }
        }
    }
    Ok(())
}

/// Restore ticks spread over `run`: the first tick, a third, two thirds and the second-to-last.
/// The thirds are computed in `u64`, so a run of any `u32` tick count is accepted.
pub fn restore_ticks(run: &DetRun) -> Vec<u32> {
    let n = run.ticks;
    let two_thirds = (u64::from(n) * 2 / 3) as u32;
    let mut at = vec![0, n / 3, two_thirds, n.saturating_sub(2)];
    at.retain(|&t| t < n);
    at.dedup();
    at
}

fn hash(s: &dyn DetScenario) -> u64 {
    let mut h = StateHasher::new();
    s.hash_state(&mut h);
    h.finish()
}

fn logged(s: &dyn DetScenario) -> Vec<FieldValue> {
    let mut h = StateHasher::with_log();
    s.hash_state(&mut h);
    h.into_fields()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tick::TickRate;

    /// A body that comes to rest and falls asleep after [`Sleeper::SLEEP_AFTER`] quiet ticks; a
    /// sleeping body ignores the periodic kick. `hash_timer` decides whether the timer is hashed.
    struct Sleeper {
        hash_timer: bool,
        x: f32,
        v: f32,
        quiet: u32,
    }

    impl Sleeper {
        const SLEEP_AFTER: u32 = 20;

        fn boxed(hash_timer: bool) -> Box<dyn DetScenario> {
            Box::new(Sleeper {
                hash_timer,
                x: 0.0,
                v: 0.0,
                quiet: 0,
            })
        }
    }

    impl DetScenario for Sleeper {
        fn name(&self) -> &str {
            "sleeper"
        }

        fn default_run(&self) -> DetRun {
            DetRun::new(1, 200, TickRate::DEFAULT)
        }

        fn reset(&mut self, _run: &DetRun) {
            self.x = 0.0;
            self.v = 2.0;
            self.quiet = 0;
        }

        fn step(&mut self, tick: u32) {
            let asleep = self.quiet >= Self::SLEEP_AFTER;
            if tick % 50 == 49 && !asleep {
                self.v += 1.0;
            }
            self.x += self.v / 60.0;
            self.v *= 0.5;
            if self.v.abs() < 1e-3 {
                self.v = 0.0;
                self.quiet += 1;
            } else {
                self.quiet = 0;
            }
        }

        fn hash_state(&self, h: &mut StateHasher) {
            h.f32("x", self.x);
            h.f32("v", self.v);
            if self.hash_timer {
                h.u32("quiet", self.quiet);
            }
        }

        fn restore_state(&mut self, r: &mut FieldReader<'_>) -> bool {
            self.x = r.f32("x");
            self.v = r.f32("v");
            if self.hash_timer {
                self.quiet = r.u32("quiet");
            }
            true
        }
    }

    #[test]
    fn an_unhashed_sleep_timer_fails_restore_and_continue() {
        let run = DetRun::new(1, 200, TickRate::DEFAULT);
        // The body is at rest, timer running, when tick 30 is restored: the restored copy's timer
        // starts again from 0 and it is still awake when the kick at tick 49 arrives.
        let err = check_restore(&|| Sleeper::boxed(false), &run, &[30])
            .expect_err("the timer is read by a later tick but never hashed");
        match err {
            RestoreError::Diverged {
                restored_at, tick, ..
            } => {
                assert_eq!(restored_at, 30);
                assert_eq!(tick, 49);
            }
            other => panic!("expected Diverged, got {other}"),
        }
        check_restore(&|| Sleeper::boxed(true), &run, &[0, 30, 120, 198])
            .expect("with the timer hashed, restore-and-continue holds");
    }

    #[test]
    fn a_restore_that_skips_or_misnames_a_field_is_a_read_error() {
        struct Skips(Box<dyn DetScenario>);
        impl DetScenario for Skips {
            fn name(&self) -> &str {
                "skips"
            }
            fn default_run(&self) -> DetRun {
                self.0.default_run()
            }
            fn reset(&mut self, run: &DetRun) {
                self.0.reset(run);
            }
            fn step(&mut self, tick: u32) {
                self.0.step(tick);
            }
            fn hash_state(&self, h: &mut StateHasher) {
                self.0.hash_state(h);
            }
            fn restore_state(&mut self, r: &mut FieldReader<'_>) -> bool {
                let _ = r.f32("x");
                true
            }
        }
        let run = DetRun::new(1, 60, TickRate::DEFAULT);
        let err = check_restore(&|| Box::new(Skips(Sleeper::boxed(true))), &run, &[10])
            .expect_err("skipping a hashed field must fail restore");
        assert!(
            matches!(&err, RestoreError::Read { message, .. } if message.contains("`v`")),
            "{err}"
        );

        let fields = vec![FieldValue {
            name: "car[0].pos_x".into(),
            bits: 0,
        }];
        let mut r = FieldReader::new(&fields);
        r.item("car", 1);
        assert!(!r.next_is("pos_x"));
        let _ = r.f32("pos_x");
        let e = r
            .finish()
            .expect_err("reading under the wrong item index must fail finish");
        assert!(e.contains("car[1].pos_x") && e.contains("car[0].pos_x"), "{e}");
    }

    #[test]
    fn f64_fields_hash_by_bits_with_nans_folded_and_read_back() {
        use crate::golden::canonical_f64_bits;

        let hash_of = |v: f64| {
            let mut h = StateHasher::new();
            h.f64("p", v);
            h.finish()
        };
        assert_eq!(hash_of(f64::NAN), hash_of(f64::from_bits(0xfff8_0000_0000_0001)));
        // Every NaN hashes as one: either sign, quiet or signaling, any payload.
        for bits in [
            0x7ff8_0000_0000_0000u64,
            0xfff8_0000_0000_0000,
            0x7ff0_0000_0000_0001,
            0xffff_ffff_ffff_ffff,
            0x7ff4_dead_0000_0001,
        ] {
            let v = f64::from_bits(bits);
            assert_eq!(canonical_f64_bits(v), 0x7ff8_0000_0000_0000, "bits {bits:#x}");
            assert_eq!(hash_of(v), hash_of(f64::NAN), "bits {bits:#x}");
        }
        assert_ne!(hash_of(0.0), hash_of(-0.0));
        assert_ne!(hash_of(1.0), hash_of(f64::from_bits(1.0f64.to_bits() + 1)));
        // An f32 and an f64 of the same value are different words.
        let mut h32 = StateHasher::new();
        h32.f32("p", 1.0);
        assert_ne!(h32.finish(), hash_of(1.0));

        let big = 6_371_000.123_456_789_f64;
        let mut h = StateHasher::with_log();
        h.f64("p", big);
        h.f64("q", -0.0);
        let fields = h.into_fields();
        let mut r = FieldReader::new(&fields);
        assert_eq!(r.f64("p").to_bits(), big.to_bits());
        assert_eq!(r.f64("q").to_bits(), (-0.0f64).to_bits());
        r.finish().expect("both fields read");
    }

    #[test]
    fn unsupported_and_out_of_run_ticks_are_reported() {
        let run = DetRun::new(1, 10, TickRate::DEFAULT);
        let make = || Box::new(super::super::vectors::MathRngFixedScenario::new()) as Box<dyn DetScenario>;
        assert!(matches!(
            check_restore(&make, &run, &[0]),
            Err(RestoreError::Unsupported(_))
        ));
        assert!(matches!(
            check_restore(&|| Sleeper::boxed(true), &run, &[10]),
            Err(RestoreError::BadTick { tick: 10, .. })
        ));
        assert_eq!(restore_ticks(&run), vec![0, 3, 6, 8]);
        assert_eq!(restore_ticks(&DetRun::new(1, 1, TickRate::DEFAULT)), vec![0]);
    }

    /// `DetRun` bounds its tick count by `u32` alone, so two thirds of the largest runs are
    /// computed in `u64`: `n * 2` overflows for `n >= 0x8000_0000` (a panic with overflow checks
    /// on, a wrong tick without them).
    #[test]
    fn restore_ticks_stay_inside_a_run_of_any_u32_length() {
        let ticks = |n: u32| restore_ticks(&DetRun::new(1, n, TickRate::DEFAULT));
        assert_eq!(ticks(0x8000_0000), vec![0, 0x2AAA_AAAA, 0x5555_5555, 0x7FFF_FFFE]);
        assert_eq!(ticks(u32::MAX), vec![0, 0x5555_5555, 0xAAAA_AAAA, u32::MAX - 2]);
        for n in [6u32, 7, 8, 9, 100, 0x7FFF_FFFF, 0x8000_0001] {
            let at = ticks(n);
            assert!(at.iter().all(|&t| t < n), "n = {n:#x}: {at:?}");
            assert!(at.windows(2).all(|w| w[0] <= w[1]), "n = {n:#x}: {at:?}");
            assert_eq!(at.first(), Some(&0), "n = {n:#x}: {at:?}");
            assert_eq!(at.last(), Some(&(n - 2)), "n = {n:#x}: {at:?}");
        }
    }

    /// A restore that reads a field `hash_state` never wrote reads past the last hashed field:
    /// the check reports a read error before any tick is resumed, and the reader itself returns
    /// zero bits and keeps the first error instead of panicking.
    #[test]
    fn a_restore_that_reads_past_the_last_hashed_field_is_a_read_error() {
        struct Overreads(Box<dyn DetScenario>);
        impl DetScenario for Overreads {
            fn name(&self) -> &str {
                "overreads"
            }
            fn default_run(&self) -> DetRun {
                self.0.default_run()
            }
            fn reset(&mut self, run: &DetRun) {
                self.0.reset(run);
            }
            fn step(&mut self, tick: u32) {
                self.0.step(tick);
            }
            fn hash_state(&self, h: &mut StateHasher) {
                self.0.hash_state(h);
            }
            fn restore_state(&mut self, r: &mut FieldReader<'_>) -> bool {
                self.0.restore_state(r);
                let _ = r.u32("extra");
                true
            }
        }
        let run = DetRun::new(1, 60, TickRate::DEFAULT);
        let err = check_restore(&|| Box::new(Overreads(Sleeper::boxed(true))), &run, &[10])
            .expect_err("a field hash_state never wrote cannot be restored");
        assert!(
            matches!(
                &err,
                RestoreError::Read { message, .. }
                    if message.contains("`extra`") && message.contains("past the last hashed field")
            ),
            "{err}"
        );

        let mut r = FieldReader::new(&[]);
        assert_eq!(r.u32("quiet"), 0);
        let e = r.finish().expect_err("nothing was hashed");
        assert!(
            e.contains("`quiet`") && e.contains("past the last hashed field"),
            "{e}"
        );

        let fields = vec![FieldValue {
            name: "x".into(),
            bits: 0,
        }];
        let mut r = FieldReader::new(&fields);
        let _ = r.f32("x");
        assert_eq!(r.f32("v"), 0.0);
        assert_eq!(r.u32("quiet"), 0);
        assert!(!r.bool("awake"));
        let e = r.finish().expect_err("read past the only field");
        assert!(
            e.contains("`v`") && e.contains("past the last hashed field"),
            "{e}"
        );
    }
}
