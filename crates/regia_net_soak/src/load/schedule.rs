// SPDX-License-Identifier: MPL-2.0
//! Join and leave schedules: when each bot connects and disconnects during a run.

use serde::{Deserialize, Serialize};

use super::input::mix64;

/// How the bots arrive and leave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Schedule {
    /// Every bot joins at once at the start and stays. A struct variant (with no fields) so a
    /// stray field such as `over_ms` is refused rather than ignored.
    Burst {},
    /// Bots join one by one, evenly spread over `over_ms`, and stay.
    Ramp {
        /// The ramp's length in milliseconds.
        over_ms: u64,
    },
    /// Bots ramp in over `over_ms`, then each plays sessions of about `session_ms` (each session
    /// 75 % to 125 % of it, a fixed function of the seed, bot and session, so bots do not leave
    /// in lock step), leaves, and joins again as a new client `gap_ms` later.
    Churn {
        /// The ramp's length in milliseconds.
        over_ms: u64,
        /// The mean session length in milliseconds.
        session_ms: u64,
        /// The time between a leave and the next join, in milliseconds.
        gap_ms: u64,
    },
}

impl Default for Schedule {
    fn default() -> Self {
        Self::Ramp { over_ms: 5_000 }
    }
}

/// What a schedule event does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleAction {
    /// The bot connects as a new client.
    Join,
    /// The bot disconnects.
    Leave,
}

/// One join or leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ScheduleEvent {
    /// Milliseconds after the start of the run.
    pub at_ms: u64,
    /// The bot.
    pub bot: u32,
    /// Join or leave.
    pub action: ScheduleAction,
}

impl Schedule {
    /// Stable lowercase name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Burst {} => "burst",
            Self::Ramp { .. } => "ramp",
            Self::Churn { .. } => "churn",
        }
    }

    /// Every join and leave of `bots` bots during a run of `duration_ms`, sorted by time (then
    /// bot). Events at or after the end are left out: the fleet disconnects every bot at the end.
    pub fn events(&self, bots: u32, duration_ms: u64, seed: u64) -> Vec<ScheduleEvent> {
        let ramp_at = |over_ms: u64, bot: u32| {
            if bots <= 1 {
                0
            } else {
                over_ms.saturating_mul(u64::from(bot)) / u64::from(bots)
            }
        };
        let mut events = Vec::new();
        for bot in 0..bots {
            match *self {
                Self::Burst {} => events.push(join(0, bot)),
                Self::Ramp { over_ms } => events.push(join(ramp_at(over_ms, bot), bot)),
                Self::Churn {
                    over_ms,
                    session_ms,
                    gap_ms,
                } => {
                    let mut at = ramp_at(over_ms, bot);
                    let mut session = 0u64;
                    while at < duration_ms {
                        events.push(join(at, bot));
                        let h = mix64(seed ^ mix64(u64::from(bot) << 32 | session));
                        // 75 % to 125 % of the mean, at least 1 ms.
                        let length = (session_ms.saturating_mul(75 + h % 51) / 100).max(1);
                        let leave_at = at.saturating_add(length);
                        if leave_at >= duration_ms {
                            break;
                        }
                        events.push(ScheduleEvent {
                            at_ms: leave_at,
                            bot,
                            action: ScheduleAction::Leave,
                        });
                        at = leave_at.saturating_add(gap_ms.max(1));
                        session += 1;
                    }
                }
            }
        }
        events.retain(|e| e.at_ms < duration_ms.max(1));
        events.sort();
        events
    }
}

fn join(at_ms: u64, bot: u32) -> ScheduleEvent {
    ScheduleEvent {
        at_ms,
        bot,
        action: ScheduleAction::Join,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joins(events: &[ScheduleEvent]) -> usize {
        events.iter().filter(|e| e.action == ScheduleAction::Join).count()
    }

    #[test]
    fn burst_joins_everyone_at_zero() {
        let events = Schedule::Burst {}.events(5, 1_000, 1);
        assert_eq!(events.len(), 5);
        assert!(
            events
                .iter()
                .all(|e| e.at_ms == 0 && e.action == ScheduleAction::Join)
        );
    }

    #[test]
    fn ramp_spreads_joins_evenly() {
        let events = Schedule::Ramp { over_ms: 1_000 }.events(4, 10_000, 1);
        let at: Vec<u64> = events.iter().map(|e| e.at_ms).collect();
        assert_eq!(at, vec![0, 250, 500, 750]);
    }

    #[test]
    fn churn_alternates_join_and_leave_per_bot_inside_the_run() {
        let schedule = Schedule::Churn {
            over_ms: 400,
            session_ms: 1_000,
            gap_ms: 200,
        };
        let events = schedule.events(4, 5_000, 9);
        assert_eq!(events, schedule.events(4, 5_000, 9), "deterministic");
        assert!(joins(&events) > 4, "bots rejoin");
        for bot in 0..4 {
            let mine: Vec<&ScheduleEvent> = events.iter().filter(|e| e.bot == bot).collect();
            for (k, e) in mine.iter().enumerate() {
                let expect = if k % 2 == 0 {
                    ScheduleAction::Join
                } else {
                    ScheduleAction::Leave
                };
                assert_eq!(e.action, expect, "bot {bot} event {k}");
                assert!(e.at_ms < 5_000);
            }
            for pair in mine.windows(2) {
                let gap = pair[1].at_ms - pair[0].at_ms;
                match pair[0].action {
                    ScheduleAction::Join => assert!((750..=1_250).contains(&gap), "session {gap}"),
                    ScheduleAction::Leave => assert_eq!(gap, 200),
                }
            }
        }
    }

    #[test]
    fn schedules_parse_from_toml() {
        #[derive(Deserialize)]
        struct Doc {
            schedule: Schedule,
        }
        let doc: Doc =
            toml::from_str("[schedule]\nkind = \"churn\"\nover_ms = 10\nsession_ms = 20\ngap_ms = 5\n")
                .expect("parses");
        assert_eq!(
            doc.schedule,
            Schedule::Churn {
                over_ms: 10,
                session_ms: 20,
                gap_ms: 5
            }
        );
        assert!(toml::from_str::<Doc>("[schedule]\nkind = \"burst\"\nover_ms = 1\n").is_err());
        assert!(toml::from_str::<Doc>("[schedule]\nkind = \"ramp\"\nover_s = 1\n").is_err());
    }
}
