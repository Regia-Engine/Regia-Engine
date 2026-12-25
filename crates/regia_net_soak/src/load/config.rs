// SPDX-License-Identifier: MPL-2.0
//! The load bot's configuration: a TOML file, then command-line flags over it.
//!
//! ```toml
//! target = "127.0.0.1:7777"
//! bots = 64
//! duration_s = 60
//! seed = 7
//!
//! [schedule]
//! kind = "churn"      # burst | ramp | churn
//! over_ms = 10000
//! session_ms = 20000
//! gap_ms = 3000
//!
//! [input]
//! kind = "random_walk" # random_walk | scripted
//! hold_ticks = 15
//!
//! [link]               # every bot
//! loss = 0.01
//! delay_ms = 40
//! jitter_ms = 10
//!
//! [[link.groups]]      # bots 48..64 on a worse link
//! first = 48
//! count = 16
//! loss = 0.05
//! delay_ms = 120
//! jitter_ms = 30
//! ```

use std::net::SocketAddr;

use regia_net::prelude::{ClientConfig, ConditionerConfig};
use regia_net::{CryptoMode, ServerKey};
use serde::{Deserialize, Serialize};

use super::addr::{DEFAULT_TARGET, parse_target};
use super::fleet::{FleetConfig, FleetRoute};
use super::game::LoadInput;
use super::input::{LoadInputs, RandomWalk, Scripted};
use super::schedule::Schedule;

/// Port used when a target or relay address has none.
pub const DEFAULT_PORT: u16 = 7777;

/// Most bots one run may name (all processes together).
pub const MAX_BOTS: u32 = 4096;

/// How the bots pick their inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputSection {
    /// `random_walk` or `scripted`.
    pub kind: String,
    /// Random walk: ticks a direction is held.
    pub hold_ticks: u64,
    /// Scripted: `[dx, dy, buttons]` per tick, looped; bot `b` starts `b` steps in.
    pub script: Vec<[i8; 3]>,
}

impl Default for InputSection {
    fn default() -> Self {
        Self {
            kind: "random_walk".to_owned(),
            hold_ticks: 15,
            script: Vec::new(),
        }
    }
}

/// One link profile: loss fraction, one-way delay and jitter, in each direction of a bot's link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinkProfile {
    /// Fraction of datagrams dropped (0..=1).
    pub loss: f64,
    /// Added one-way delay in milliseconds.
    pub delay_ms: u64,
    /// Random extra delay up to this many milliseconds.
    pub jitter_ms: u64,
}

impl LinkProfile {
    /// The client conditioner for this profile; disabled when the profile adds nothing.
    pub fn conditioner(&self) -> ConditionerConfig {
        if self.loss <= 0.0 && self.delay_ms == 0 && self.jitter_ms == 0 {
            return ConditionerConfig::default();
        }
        ConditionerConfig {
            enabled: true,
            loss: self.loss.clamp(0.0, 1.0),
            delay_ms: self.delay_ms,
            jitter_ms: self.jitter_ms,
            ..ConditionerConfig::default()
        }
    }
}

/// A range of bots with their own link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinkGroup {
    /// First bot id of the group.
    pub first: u32,
    /// Bots in the group.
    pub count: u32,
    /// Fraction of datagrams dropped.
    pub loss: f64,
    /// One-way delay in milliseconds.
    pub delay_ms: u64,
    /// Jitter in milliseconds.
    pub jitter_ms: u64,
}

/// Every bot's link, then groups that override it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinkSection {
    /// Fraction of datagrams dropped for every bot.
    pub loss: f64,
    /// One-way delay for every bot.
    pub delay_ms: u64,
    /// Jitter for every bot.
    pub jitter_ms: u64,
    /// Ranges with their own link; a later group wins where two overlap.
    pub groups: Vec<LinkGroup>,
}

impl LinkSection {
    /// Bot `bot`'s link.
    pub fn profile(&self, bot: u32) -> LinkProfile {
        let mut p = LinkProfile {
            loss: self.loss,
            delay_ms: self.delay_ms,
            jitter_ms: self.jitter_ms,
        };
        for g in &self.groups {
            if bot >= g.first && bot - g.first < g.count {
                p = LinkProfile {
                    loss: g.loss,
                    delay_ms: g.delay_ms,
                    jitter_ms: g.jitter_ms,
                };
            }
        }
        p
    }
}

/// Joining through a relay by join code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelaySection {
    /// The relay's address (`ip:port`, or `localhost:port`). Empty: connect direct.
    pub addr: String,
    /// The server's join code.
    pub code: String,
    /// A file holding the join code (the server's `--code-file`), read when `code` is empty.
    pub code_file: String,
}

/// The whole load-bot configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoadConfig {
    /// The server (`ip:port`, `ip`, `localhost[:port]`). Literal addresses only: no DNS lookups.
    pub target: String,
    /// Bots in the run.
    pub bots: u32,
    /// Run length in seconds.
    pub duration_s: f64,
    /// Seed for the schedule, inputs, relay keys and link conditioners.
    pub seed: u64,
    /// When bots join and leave.
    pub schedule: Schedule,
    /// How bots pick inputs.
    pub input: InputSection,
    /// Per-bot loss, latency and jitter.
    pub link: LinkSection,
    /// Join through a relay.
    pub relay: RelaySection,
    /// `off`, `auto` (encrypt off loopback) or `required`.
    pub crypto: String,
    /// The server key to pin (hex, as the server prints it). Empty: accept any.
    pub server_key: String,
    /// Bot processes to spread the bots over.
    pub procs: u32,
    /// Handshake timeout per join attempt in milliseconds.
    pub connect_timeout_ms: u64,
}

impl Default for LoadConfig {
    fn default() -> Self {
        Self {
            target: DEFAULT_TARGET.to_string(),
            bots: 4,
            duration_s: 10.0,
            seed: 1,
            schedule: Schedule::default(),
            input: InputSection::default(),
            link: LinkSection::default(),
            relay: RelaySection::default(),
            crypto: "auto".to_owned(),
            server_key: String::new(),
            procs: 1,
            connect_timeout_ms: 10_000,
        }
    }
}

/// Parses `off`, `auto` or `required`.
pub fn parse_crypto(text: &str) -> Result<CryptoMode, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(CryptoMode::Off),
        "auto" | "" => Ok(CryptoMode::Auto),
        "required" => Ok(CryptoMode::Required),
        other => Err(format!("crypto `{other}`: expected off, auto or required")),
    }
}

/// Parses a shard `k/n` with `k < n`.
pub fn parse_shard(text: &str) -> Result<(u32, u32), String> {
    let (k, n) = text
        .split_once('/')
        .ok_or_else(|| format!("shard `{text}`: expected k/n"))?;
    let k: u32 = k
        .trim()
        .parse()
        .map_err(|_| format!("shard `{text}`: bad index"))?;
    let n: u32 = n
        .trim()
        .parse()
        .map_err(|_| format!("shard `{text}`: bad count"))?;
    if n == 0 || k >= n {
        return Err(format!("shard `{text}`: need 0 <= k < n"));
    }
    Ok((k, n))
}

fn flag_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn num<T: std::str::FromStr>(text: &str, flag: &str) -> Result<T, String> {
    text.trim()
        .parse()
        .map_err(|_| format!("{flag}: `{text}` is not a number"))
}

fn ms(seconds: f64) -> u64 {
    (seconds.max(0.0) * 1000.0).round() as u64
}

/// A seconds flag in milliseconds: a finite number of seconds, zero or more.
fn seconds_flag(text: &str, flag: &str) -> Result<u64, String> {
    let s: f64 = num(text, flag)?;
    if !(s.is_finite() && s >= 0.0) {
        return Err(format!("{flag}: `{text}` must be a number of seconds >= 0"));
    }
    Ok(ms(s))
}

/// Checks one loss fraction: finite and in `0..=1`.
fn check_loss(loss: f64, field: &str) -> Result<(), String> {
    if loss.is_finite() && (0.0..=1.0).contains(&loss) {
        Ok(())
    } else {
        Err(format!("{field} = {loss}: a loss fraction must be in 0..=1"))
    }
}

/// The flags the bot process itself handles (not part of [`LoadConfig`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessFlags {
    /// `--shard k/n`: run only these bots (set by the parent for its children).
    pub shard: Option<(u32, u32)>,
    /// `--summary PATH`: write the JSON summary here.
    pub summary: Option<String>,
    /// `--quiet`: no table on stdout.
    pub quiet: bool,
}

/// The usage text for `net_load_bot`.
pub const USAGE: &str = "\
net_load_bot: headless regia_net load clients (sends only to the target you name; default localhost)

  --config PATH        TOML file (see the book page \"Rehearsing a stress test\");
                       every other flag overrides it, wherever it appears
  --target ADDR        server ip[:port] or localhost[:port]      (default 127.0.0.1:7777)
  --relay ADDR         join through this relay ...
  --code CODE          ... with this join code
  --code-file PATH     ... or the code in this file (waits up to 10 s for it)
  --bots N             bots in the run                           (default 4)
  --duration-s S       run length                                (default 10)
  --schedule KIND      burst | ramp | churn                      (default ramp)
  --ramp-s S           ramp/churn: spread first joins over S seconds
  --session-s S        churn: mean session length
  --gap-s S            churn: time offline between sessions
  --loss F             per-bot datagram loss fraction, each way
  --delay-ms MS        per-bot one-way delay
  --jitter-ms MS       per-bot jitter
  --input KIND         random-walk | scripted
  --seed N             run seed                                  (default 1)
  --crypto MODE        off | auto | required                     (default auto)
  --server-key HEX     pin the server's key
  --connect-timeout-ms MS  give up on a join after MS              (default 10000)
  --procs N            spread the bots over N processes
  --summary PATH       write the JSON summary here
  --quiet              no text table
";

impl LoadConfig {
    /// Parses a TOML configuration.
    ///
    /// # Errors
    ///
    /// The TOML error text when the file does not parse or names an unknown field.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// Applies command-line flags over `self` (a `--config` flag is read first, wherever it is).
    ///
    /// # Errors
    ///
    /// A message naming the bad flag.
    pub fn apply_args(
        mut self,
        args: &[String],
        read_file: &dyn Fn(&str) -> Result<String, String>,
    ) -> Result<(Self, ProcessFlags), String> {
        if let Some(pos) = args.iter().position(|a| a == "--config") {
            let path = args
                .get(pos + 1)
                .ok_or_else(|| "--config needs a value".to_owned())?;
            self = Self::from_toml(&read_file(path)?).map_err(|e| format!("{path}: {e}"))?;
        }
        let mut flags = ProcessFlags::default();
        let mut schedule = self.schedule.clone();
        let mut ramp_ms: Option<u64> = None;
        let mut session_ms: Option<u64> = None;
        let mut gap_ms: Option<u64> = None;
        let mut i = 0;
        while i < args.len() {
            let flag = args[i].as_str();
            match flag {
                "--config" => {
                    i += 1;
                }
                "--target" => self.target = flag_value(args, &mut i, flag)?.to_owned(),
                "--relay" => self.relay.addr = flag_value(args, &mut i, flag)?.to_owned(),
                "--code" => self.relay.code = flag_value(args, &mut i, flag)?.to_owned(),
                "--code-file" => self.relay.code_file = flag_value(args, &mut i, flag)?.to_owned(),
                "--bots" => self.bots = num(flag_value(args, &mut i, flag)?, flag)?,
                "--duration-s" => self.duration_s = num(flag_value(args, &mut i, flag)?, flag)?,
                "--seed" => self.seed = num(flag_value(args, &mut i, flag)?, flag)?,
                "--schedule" => {
                    schedule = match flag_value(args, &mut i, flag)? {
                        "burst" => Schedule::Burst {},
                        "ramp" => Schedule::default(),
                        "churn" => Schedule::Churn {
                            over_ms: 5_000,
                            session_ms: 10_000,
                            gap_ms: 2_000,
                        },
                        other => return Err(format!("--schedule `{other}`: burst, ramp or churn")),
                    }
                }
                "--ramp-s" => ramp_ms = Some(seconds_flag(flag_value(args, &mut i, flag)?, flag)?),
                "--session-s" => session_ms = Some(seconds_flag(flag_value(args, &mut i, flag)?, flag)?),
                "--gap-s" => gap_ms = Some(seconds_flag(flag_value(args, &mut i, flag)?, flag)?),
                "--loss" => self.link.loss = num(flag_value(args, &mut i, flag)?, flag)?,
                "--delay-ms" => self.link.delay_ms = num(flag_value(args, &mut i, flag)?, flag)?,
                "--jitter-ms" => self.link.jitter_ms = num(flag_value(args, &mut i, flag)?, flag)?,
                "--input" => {
                    self.input.kind = flag_value(args, &mut i, flag)?.replace('-', "_");
                }
                "--crypto" => self.crypto = flag_value(args, &mut i, flag)?.to_owned(),
                "--server-key" => self.server_key = flag_value(args, &mut i, flag)?.to_owned(),
                "--procs" => self.procs = num(flag_value(args, &mut i, flag)?, flag)?,
                "--connect-timeout-ms" => {
                    self.connect_timeout_ms = num(flag_value(args, &mut i, flag)?, flag)?;
                }
                "--shard" => flags.shard = Some(parse_shard(flag_value(args, &mut i, flag)?)?),
                "--summary" => flags.summary = Some(flag_value(args, &mut i, flag)?.to_owned()),
                "--quiet" => flags.quiet = true,
                other => return Err(format!("unknown flag `{other}` (try --help)")),
            }
            i += 1;
        }
        // A schedule flag the chosen schedule has no use for is an error, not a silent no-op.
        let unused = match schedule {
            Schedule::Burst {} => [
                ramp_ms.map(|_| "--ramp-s"),
                session_ms.map(|_| "--session-s"),
                gap_ms.map(|_| "--gap-s"),
            ],
            Schedule::Ramp { .. } => [None, session_ms.map(|_| "--session-s"), gap_ms.map(|_| "--gap-s")],
            Schedule::Churn { .. } => [None, None, None],
        };
        if let Some(flag) = unused.into_iter().flatten().next() {
            return Err(format!(
                "{flag} does not apply to the {} schedule",
                schedule.name()
            ));
        }
        match &mut schedule {
            Schedule::Burst {} => {}
            Schedule::Ramp { over_ms } => {
                if let Some(v) = ramp_ms {
                    *over_ms = v;
                }
            }
            Schedule::Churn {
                over_ms,
                session_ms: s,
                gap_ms: g,
            } => {
                if let Some(v) = ramp_ms {
                    *over_ms = v;
                }
                if let Some(v) = session_ms {
                    *s = v;
                }
                if let Some(v) = gap_ms {
                    *g = v;
                }
            }
        }
        self.schedule = schedule;
        Ok((self, flags))
    }

    /// Checks the configuration and builds the bots' input generator.
    ///
    /// # Errors
    ///
    /// A message naming the bad field.
    pub fn inputs(&self) -> Result<LoadInputs, String> {
        match self.input.kind.as_str() {
            "random_walk" => Ok(LoadInputs::RandomWalk(RandomWalk::new(
                self.seed,
                self.input.hold_ticks.max(1),
            ))),
            "scripted" => {
                let steps = self
                    .input
                    .script
                    .iter()
                    .enumerate()
                    .map(|(k, &[dx, dy, b])| {
                        Ok(LoadInput {
                            dx,
                            dy,
                            buttons: u8::try_from(b)
                                .map_err(|_| format!("input.script[{k}]: buttons {b} must be 0..=127"))?,
                        })
                    })
                    .collect::<Result<Vec<LoadInput>, String>>()?;
                if steps.is_empty() {
                    return Err("input.kind = \"scripted\" needs input.script".to_owned());
                }
                Ok(LoadInputs::Scripted(Scripted { steps }))
            }
            other => Err(format!("input kind `{other}`: random_walk or scripted")),
        }
    }

    /// The fleet for shard `shard` of this run. `code` is the join code when the run goes through
    /// a relay (the caller reads `relay.code_file`).
    ///
    /// # Errors
    ///
    /// A message naming the bad field.
    pub fn fleet(&self, shard: (u32, u32), code: Option<&str>) -> Result<FleetConfig, String> {
        if self.bots == 0 || self.bots > MAX_BOTS {
            return Err(format!("bots must be 1..={MAX_BOTS}"));
        }
        if !(self.duration_s.is_finite() && self.duration_s > 0.0) {
            return Err("duration_s must be > 0".to_owned());
        }
        let duration_ms = ms(self.duration_s);
        if self.connect_timeout_ms == 0 {
            return Err("connect_timeout_ms must be > 0 (0 times out every join)".to_owned());
        }
        check_loss(self.link.loss, "link.loss")?;
        for (k, g) in self.link.groups.iter().enumerate() {
            check_loss(g.loss, &format!("link.groups[{k}].loss"))?;
        }
        if let Schedule::Ramp { over_ms } | Schedule::Churn { over_ms, .. } = self.schedule {
            // The last bot joins at `over_ms * (bots - 1) / bots` (`Schedule::events`); a ramp that
            // puts it at or past the end would leave bots that never join.
            let last = over_ms.saturating_mul(u64::from(self.bots - 1)) / u64::from(self.bots);
            if last >= duration_ms {
                return Err(format!(
                    "schedule over_ms = {over_ms} is too long for a {duration_ms} ms run: the last \
                     bots would never join"
                ));
            }
        }
        if let Schedule::Churn { session_ms: 0, .. } = self.schedule {
            return Err("schedule session_ms must be > 0 for churn".to_owned());
        }
        let route = if self.relay.addr.is_empty() {
            FleetRoute::Direct(parse_target(&self.target, DEFAULT_PORT)?)
        } else {
            let relay: SocketAddr = parse_target(&self.relay.addr, DEFAULT_PORT)?;
            let code = code
                .map(str::to_owned)
                .or_else(|| (!self.relay.code.is_empty()).then(|| self.relay.code.clone()))
                .ok_or_else(|| "a relay run needs --code or --code-file".to_owned())?;
            FleetRoute::Relay { relay, code }
        };
        let server_key = if self.server_key.is_empty() {
            None
        } else {
            Some(
                ServerKey::parse(self.server_key.trim())
                    .ok_or_else(|| format!("server_key `{}` is not a key", self.server_key))?,
            )
        };
        let client = ClientConfig {
            crypto: parse_crypto(&self.crypto)?,
            server_key,
            connect_timeout_ms: self.connect_timeout_ms,
            ..ClientConfig::default()
        };
        let links = (0..self.bots)
            .map(|b| self.link.profile(b).conditioner())
            .collect();
        Ok(FleetConfig {
            route,
            bots: self.bots,
            shard,
            schedule: self.schedule.clone(),
            duration_ms,
            seed: self.seed,
            client,
            links,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn no_file(_: &str) -> Result<String, String> {
        Err("no files in this test".to_owned())
    }

    #[test]
    fn toml_sets_every_section() {
        let cfg = LoadConfig::from_toml(
            r#"
            target = "127.0.0.1:9000"
            bots = 64
            duration_s = 30
            seed = 9
            [schedule]
            kind = "churn"
            over_ms = 1000
            session_ms = 2000
            gap_ms = 300
            [input]
            kind = "scripted"
            script = [[1, 0, 0], [0, -1, 1]]
            [link]
            loss = 0.01
            delay_ms = 40
            [[link.groups]]
            first = 48
            count = 16
            loss = 0.1
            delay_ms = 120
            jitter_ms = 30
            "#,
        )
        .expect("parses");
        assert_eq!(cfg.bots, 64);
        assert_eq!(cfg.link.profile(0).delay_ms, 40);
        assert_eq!(cfg.link.profile(47).delay_ms, 40);
        assert_eq!(cfg.link.profile(48).delay_ms, 120);
        assert_eq!(cfg.link.profile(63).jitter_ms, 30);
        assert_eq!(cfg.link.profile(64).delay_ms, 40);
        assert!(matches!(cfg.inputs(), Ok(LoadInputs::Scripted(s)) if s.steps.len() == 2));
        let fleet = cfg.fleet((0, 1), None).expect("fleet");
        assert_eq!(
            fleet.route,
            FleetRoute::Direct("127.0.0.1:9000".parse().expect("addr"))
        );
        assert_eq!(fleet.duration_ms, 30_000);
        assert_eq!(fleet.links.len(), 64);
        assert!(fleet.links[0].enabled && fleet.links[50].delay_ms == 120);
    }

    #[test]
    fn unknown_toml_fields_are_refused() {
        assert!(LoadConfig::from_toml("bots = 4\nbogus = 1\n").is_err());
        assert!(LoadConfig::from_toml("[link]\nlos = 0.1\n").is_err());
    }

    #[test]
    fn flags_override_the_file() {
        let file = |_: &str| Ok("bots = 10\nduration_s = 5\n".to_owned());
        let (cfg, flags) = LoadConfig::default()
            .apply_args(
                &args("--bots 200 --config f.toml --schedule churn --session-s 4 --gap-s 0.5 --shard 1/3 --summary s.json --loss 0.02"),
                &file,
            )
            .expect("parses");
        assert_eq!(cfg.bots, 200);
        assert_eq!(cfg.duration_s, 5.0);
        assert_eq!(
            cfg.schedule,
            Schedule::Churn {
                over_ms: 5_000,
                session_ms: 4_000,
                gap_ms: 500
            }
        );
        assert_eq!(flags.shard, Some((1, 3)));
        assert_eq!(flags.summary.as_deref(), Some("s.json"));
        assert_eq!(cfg.link.profile(7).loss, 0.02);
    }

    #[test]
    fn bad_flags_and_values_are_refused() {
        let d = LoadConfig::default;
        assert!(d().apply_args(&args("--bogus"), &no_file).is_err());
        assert!(d().apply_args(&args("--bots"), &no_file).is_err());
        assert!(d().apply_args(&args("--bots many"), &no_file).is_err());
        assert!(d().apply_args(&args("--shard 3/3"), &no_file).is_err());
        assert!(d().apply_args(&args("--schedule wave"), &no_file).is_err());
        let (cfg, _) = d()
            .apply_args(&args("--target 0.0.0.0:1"), &no_file)
            .expect("flags parse");
        assert!(cfg.fleet((0, 1), None).is_err(), "unspecified target refused");
        let (cfg, _) = d()
            .apply_args(&args("--relay 127.0.0.1:7000"), &no_file)
            .expect("flags parse");
        assert!(cfg.fleet((0, 1), None).is_err(), "relay needs a code");
        assert!(matches!(
            cfg.fleet((0, 1), Some("ABC123")).map(|f| f.route),
            Ok(FleetRoute::Relay { .. })
        ));
        assert!(parse_crypto("maybe").is_err());
    }

    #[test]
    fn out_of_range_values_fail_with_a_message() {
        let d = LoadConfig::default;
        let fleet_err = |text: &str| {
            let (cfg, _) = d().apply_args(&args(text), &no_file).expect("flags parse");
            cfg.fleet((0, 1), None).err().unwrap_or_default()
        };
        assert!(fleet_err("--loss 1.5").contains("link.loss"));
        assert!(fleet_err("--loss -0.1").contains("0..=1"));
        assert!(fleet_err("--loss NaN").contains("link.loss"));
        assert!(fleet_err("--connect-timeout-ms 0").contains("connect_timeout_ms"));
        assert!(fleet_err("--duration-s 10 --ramp-s 20 --bots 8").contains("never join"));
        assert!(
            fleet_err("--schedule churn --session-s 0").contains("session_ms"),
            "a zero-length churn session"
        );
        // The last of 8 bots ramping over 20 s joins at 17.5 s: inside a 20 s run.
        assert_eq!(fleet_err("--duration-s 20 --ramp-s 20 --bots 8"), "");
        assert_eq!(fleet_err("--loss 1"), "");

        let group =
            LoadConfig::from_toml("[[link.groups]]\nfirst = 0\ncount = 2\nloss = 2.0\n").expect("parses");
        let err = group.fleet((0, 1), None).err().unwrap_or_default();
        assert!(err.contains("link.groups[0].loss"), "{err}");

        let flag_err = |text: &str| d().apply_args(&args(text), &no_file).err().unwrap_or_default();
        assert!(flag_err("--ramp-s -1").contains(">= 0"));
        assert!(flag_err("--ramp-s inf").contains(">= 0"));
        assert!(flag_err("--schedule burst --ramp-s 2").contains("burst"));
        assert!(
            flag_err("--session-s 2").contains("ramp"),
            "the default schedule is ramp"
        );
        assert!(flag_err("--schedule ramp --gap-s 1").contains("--gap-s"));

        let script =
            LoadConfig::from_toml("[input]\nkind = \"scripted\"\nscript = [[1, 0, -1]]\n").expect("parses");
        let err = script.inputs().err().unwrap_or_default();
        assert!(err.contains("input.script[0]"), "{err}");
    }
}
