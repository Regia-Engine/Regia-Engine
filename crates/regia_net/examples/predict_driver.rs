// SPDX-License-Identifier: MPL-2.0
//! The ECS-free client prediction driver (ADR-16136) in one file: a game supplies a tick step and
//! a comparison through `PredictedSim`, and the driver keeps the input history, the predictions,
//! the reconcile, the re-run of unacknowledged ticks and the decaying visual offset.
//!
//! A 60 Hz "server" steps the same body a few ticks behind the client and loses an input now and
//! then (it repeats the previous one, as a server does for a missing command); its states reach
//! the client `--delay` ticks late. Prints the driver's counters and the largest per-step visual
//! pop. No sockets, no ECS: `cargo run -p regia_net --no-default-features --example
//! predict_driver -- --ticks 1200 --delay 8 --loss-every 50`.

use glam::{Quat, Vec3};
use regia_net::predict_driver::{DriverSettings, PredictedSim, PredictionDriver, Reconcile};

/// A body on a line: position and velocity, stepped with an acceleration input.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Body {
    x: f32,
    v: f32,
}

/// The game side of the driver: the tick step and how to compare a prediction with the server.
struct LineGame;

impl PredictedSim for LineGame {
    type State = Body;
    type Input = f32;

    fn step(&mut self, s: &mut Body, _tick: u64, accel: &f32, _first_run: bool) {
        s.v = (s.v + *accel / 60.0) * 0.99;
        s.x += s.v / 60.0;
    }

    fn matches(&self, predicted: &Body, server: &Body) -> bool {
        predicted == server
    }

    fn error_m(&self, predicted: &Body, server: &Body) -> f32 {
        (predicted.x - server.x).abs()
    }

    fn pose(&self, s: &Body) -> (Vec3, Quat) {
        (Vec3::new(s.x, 0.0, 0.0), Quat::IDENTITY)
    }
}

fn arg(args: &[String], name: &str, default: u64) -> u64 {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// The player's stick, as an acceleration in m/s².
fn stick(tick: u64) -> f32 {
    ((tick / 30) % 5) as f32 * 2.0 - 4.0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ticks = arg(&args, "--ticks", 1_200);
    let delay = arg(&args, "--delay", 8).max(1);
    let loss_every = arg(&args, "--loss-every", 50).max(2);

    let mut driver = PredictionDriver::new(LineGame, DriverSettings::default(), Body::default());
    driver.start(0, &Body::default());

    // The server's run and the states it has sent, by tick (the example keeps them all).
    let mut server = Body::default();
    let mut server_input = 0.0f32;
    let mut sent: Vec<Body> = vec![server];
    let mut game = LineGame;

    for tick in 1..=ticks {
        // Client: predict this tick with the player's input.
        driver.predict(&stick(tick));
        // Server: the input arrives unless this one was lost; a lost one repeats the last.
        if !tick.is_multiple_of(loss_every) {
            server_input = stick(tick);
        }
        game.step(&mut server, tick, &server_input, true);
        sent.push(server);
        // The server's state for `tick - delay` arrives now.
        if let Some(at) = tick.checked_sub(delay)
            && let Some(state) = sent.get(at as usize)
        {
            match driver.on_server_state(at, state) {
                Reconcile::Corrected { resim_ticks, error_m } => println!(
                    "tick {tick}: corrected tick {at} ({error_m:.4} m off), re-ran {resim_ticks} ticks"
                ),
                Reconcile::Reset { resim_ticks, cleared } => {
                    println!("tick {tick}: reset at tick {at} (re-ran {resim_ticks}, cleared {cleared})")
                }
                _ => {}
            }
        }
        // Render: one fixed step of the visual offset; `drawn_pose` is what to draw.
        driver.advance_visual();
        let _drawn = driver.drawn_pose();
    }

    let s = driver.stats();
    println!(
        "predicted {} ticks, {} server states: {} confirmed, {} corrected, {} reset, {} re-run ticks \
         (max {} in one reconcile), max error {:.4} m, {} snaps, largest offset step {:.4} m",
        s.predicted_ticks,
        s.server_states,
        s.confirmed,
        s.corrections,
        s.resets,
        s.resim_ticks,
        s.max_resim_ticks,
        s.max_error_m,
        s.snaps,
        s.max_pop_m
    );
}
