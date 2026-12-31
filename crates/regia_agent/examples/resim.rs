// SPDX-License-Identifier: MPL-2.0
//! Save a session, edit one order and diagnose it through the in-process agent.
//! Run with `cargo run -p regia_agent --example resim`.

use regia_agent::{AgentSettings, LocalReply, call_local};
use regia_app::prelude::World;
use regia_detsim::arena::{ArenaOrder, ArenaScenario};
use regia_detsim::golden::DetScenario;
use regia_detsim::replay::{self, InputLog, TickInputs};
use regia_detsim::state;
use regia_test_utils::{TempDir, write_atomic};
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut sim = ArenaScenario::new(Default::default())?;
    sim.reset(&sim.default_run());
    let mut log = InputLog::for_sim::<ArenaScenario, 3>(0);
    log.set_start_snapshot(state::snapshot(&sim, 0)?)?;
    for tick in 0..60 {
        let frame = TickInputs::from_sorted(tick, [(0, Some(ArenaOrder::default()))])?;
        replay::step_recorded(&mut sim, frame, &mut log, true)?;
    }

    // Change the input but keep the original post-step hashes.
    let order = ArenaOrder {
        hold: true,
        sprint: false,
    };
    let entry = log.entry_mut(17).ok_or("missing tick")?;
    if !entry.inputs.replace(0, Some(order)) {
        return Err("missing seat".into());
    }
    let dir = TempDir::new("resim-example");
    write_atomic(&dir.join("session.detlog"), &log.encode()?)?;
    let mut world = World::new();
    world.insert_resource(AgentSettings {
        project_dir: Some(dir.to_path_buf()),
    });
    let request = json!({"path":"session.detlog", "window_ticks":60});
    match call_local(&mut world, "sim.resim", request, None) {
        LocalReply::Done(Ok(result)) => {
            println!("{}", serde_json::to_string_pretty(&result)?);
            if result["first_diverging_tick"] != 17 || result["system"] != "units" {
                return Err("the changed order was not located".into());
            }
        }
        LocalReply::Done(Err(error)) => return Err(error.message.into()),
        LocalReply::Pending(_) => return Err("unexpected delayed result".into()),
    }
    Ok(())
}
