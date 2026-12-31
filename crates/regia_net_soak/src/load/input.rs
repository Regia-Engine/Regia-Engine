// SPDX-License-Identifier: MPL-2.0
//! Bot inputs: the [`BotInput`] trait a game implements to drive the fleet with its own inputs, and
//! the two generators the load game ships with.

use regia_net::prelude::*;

use super::game::{LoadGame, LoadInput};

/// What a bot sends. The fleet asks for one input per tick the client owes
/// ([`regia_net::NetClient::due_input_ticks`]), so inputs go out at the server's tick rate, the
/// game's input rate. A game plugs in its own generator by implementing this for its
/// [`NetGame`] and running a [`super::fleet::Fleet`] of that game against its own server.
pub trait BotInput<G: NetGame> {
    /// The join data bot `bot` connects with.
    fn join_data(&mut self, bot: u32) -> G::JoinData;
    /// Bot `bot`'s input for `tick`.
    fn sample(&mut self, bot: u32, tick: u64) -> G::Input;
    /// A message bot `bot` received (a generator may react to the game state). Default: ignored.
    fn on_message(&mut self, bot: u32, channel: Channel, message: &G::Message) {
        let _ = (bot, channel, message);
    }
}

/// SplitMix64's output function (Steele, Lea and Flood, 2014): a well-mixed 64-bit hash of `x`.
pub fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// A random walk: each bot holds a direction for `hold_ticks` ticks, then picks another one (one of
/// the eight directions or standing still), a pure function of the seed, the bot and the tick, so
/// a run replays the same inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomWalk {
    /// The seed.
    pub seed: u64,
    /// Ticks each direction is held (at least 1).
    pub hold_ticks: u64,
}

impl RandomWalk {
    /// A walk with `seed` holding each direction `hold_ticks` ticks.
    pub fn new(seed: u64, hold_ticks: u64) -> Self {
        Self {
            seed,
            hold_ticks: hold_ticks.max(1),
        }
    }
}

impl Default for RandomWalk {
    fn default() -> Self {
        Self::new(1, 15)
    }
}

impl BotInput<LoadGame> for RandomWalk {
    fn join_data(&mut self, _bot: u32) {}

    fn sample(&mut self, bot: u32, tick: u64) -> LoadInput {
        let h = mix64(self.seed ^ mix64(u64::from(bot)) ^ mix64(tick / self.hold_ticks).rotate_left(17));
        let d = (h % 9) as i8;
        LoadInput {
            dx: d % 3 - 1,
            dy: d / 3 - 1,
            buttons: ((h >> 8) & 0x0f) as u8,
        }
    }
}

/// A scripted sequence: bot `b` sends `steps[(tick + b) % len]`, so bots share the script out of
/// phase. An empty script sends the default input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scripted {
    /// The inputs, in order.
    pub steps: Vec<LoadInput>,
}

impl BotInput<LoadGame> for Scripted {
    fn join_data(&mut self, _bot: u32) {}

    fn sample(&mut self, bot: u32, tick: u64) -> LoadInput {
        if self.steps.is_empty() {
            return LoadInput::default();
        }
        let len = self.steps.len() as u64;
        self.steps[((tick + u64::from(bot)) % len) as usize]
    }
}

/// The load game's generator chosen at run time (the binaries' `--input` flag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadInputs {
    /// [`RandomWalk`].
    RandomWalk(RandomWalk),
    /// [`Scripted`].
    Scripted(Scripted),
}

impl BotInput<LoadGame> for LoadInputs {
    fn join_data(&mut self, _bot: u32) {}

    fn sample(&mut self, bot: u32, tick: u64) -> LoadInput {
        match self {
            Self::RandomWalk(w) => w.sample(bot, tick),
            Self::Scripted(s) => s.sample(bot, tick),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_walk_is_deterministic_and_holds_its_direction() {
        let mut a = RandomWalk::new(7, 10);
        let mut b = RandomWalk::new(7, 10);
        for tick in 0..100 {
            assert_eq!(a.sample(3, tick), b.sample(3, tick));
        }
        let first = a.sample(3, 20);
        assert!((20..30).all(|t| a.sample(3, t).dx == first.dx && a.sample(3, t).dy == first.dy));
        let all: Vec<LoadInput> = (0..400).map(|t| a.sample(1, t * 10)).collect();
        assert!(
            all.iter()
                .all(|i| (-1..=1).contains(&i.dx) && (-1..=1).contains(&i.dy))
        );
        assert!(
            all.iter().any(|i| i.dx != all[0].dx || i.dy != all[0].dy),
            "the walk turns"
        );
    }

    #[test]
    fn scripted_bots_share_the_script_out_of_phase() {
        let step = |dx| LoadInput {
            dx,
            dy: 0,
            buttons: 0,
        };
        let mut s = Scripted {
            steps: vec![step(1), step(0), step(-1)],
        };
        assert_eq!(s.sample(0, 0), step(1));
        assert_eq!(s.sample(1, 0), step(0));
        assert_eq!(s.sample(0, 5), step(-1));
        assert_eq!(Scripted::default().sample(4, 9), LoadInput::default());
    }
}
