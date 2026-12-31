// SPDX-License-Identifier: MPL-2.0
//! Service 4: script VMs ticked one per task.
//!
//! Each VM owns its units (an equal share of the match) and runs one `tick(t)` callback per tick:
//! every unit scans a fixed list of other units of the same VM, steers towards the nearest and
//! counts a command. A VM touches only its own state, so VMs are independent; the results come
//! back by VM index (ascending participant order). The VM is the script host's build (Lua 5.1,
//! vendored, `send`); a VM may run on a different worker each tick but never on two at once.

use mlua::Function;

use crate::{Digest, Exec, Kernel, Shape, ordered_map};

/// The per-VM script: a seeded unit table and the tick callback.
const SCRIPT: &str = r#"
local units = {}
function init(n, seed)
  local s = seed
  for i = 1, n do
    s = (s * 16807) % 2147483647
    local x = s % 2000 - 1000
    s = (s * 16807) % 2147483647
    local z = s % 2000 - 1000
    units[i] = { x = x, z = z, hp = 100 }
  end
end
function tick(t)
  local n = #units
  local sum, commands = 0, 0
  for i = 1, n do
    local u = units[i]
    local best, bd = 0, 1e30
    for k = 1, 32 do
      local j = ((i * 7 + k * 13 + t) % n) + 1
      if j ~= i then
        local o = units[j]
        local dx, dz = o.x - u.x, o.z - u.z
        local d = dx * dx + dz * dz
        if d < bd then bd = d; best = j end
      end
    end
    if best > 0 then
      local o = units[best]
      u.x = u.x + (o.x - u.x) * 0.01
      u.z = u.z + (o.z - u.z) * 0.01
      commands = commands + 1
    end
    sum = sum + u.x * 0.5 + u.z * 0.25
  end
  return sum, commands
end
"#;

/// One VM and its tick callback (the callback is declared first so it drops before its VM).
struct Vm {
    tick: Function,
    _lua: mlua::Lua,
}

/// The Lua workload.
pub struct Lua {
    vms: Vec<Vm>,
}

impl Lua {
    /// `shape.vms` VMs sharing `shape.units` units.
    ///
    /// # Errors
    ///
    /// When the script does not load or `init` fails.
    pub fn new(shape: &Shape, seed: u64) -> Result<Self, String> {
        let per_vm = shape.units.div_ceil(shape.vms.max(1)).max(2);
        let mut vms = Vec::with_capacity(shape.vms);
        for v in 0..shape.vms.max(1) {
            let lua = mlua::Lua::new();
            lua.load(SCRIPT).exec().map_err(|e| e.to_string())?;
            let globals = lua.globals();
            let init: Function = globals.get("init").map_err(|e| e.to_string())?;
            let vm_seed = ((seed ^ (v as u64).wrapping_mul(0x9e37_79b9)) % 2_147_483_646 + 1) as f64;
            init.call::<()>((per_vm as f64, vm_seed))
                .map_err(|e| e.to_string())?;
            let tick: Function = globals.get("tick").map_err(|e| e.to_string())?;
            drop(globals);
            vms.push(Vm { tick, _lua: lua });
        }
        Ok(Lua { vms })
    }
}

impl Kernel for Lua {
    fn items(&self) -> usize {
        self.vms.len()
    }

    fn step(&mut self, tick: u32, exec: Exec) -> Result<Digest, String> {
        // One VM per task: a VM's callback never splits across workers.
        let exec = match exec {
            Exec::Serial => Exec::Serial,
            Exec::Parallel { .. } => Exec::Parallel { chunk: 1 },
        };
        let results = ordered_map(&mut self.vms, exec, |_, vm| {
            vm.tick
                .call::<(f64, f64)>(f64::from(tick))
                .map_err(|e| e.to_string())
        });
        let mut digest = Digest::default();
        for r in results {
            let (sum, commands) = r?;
            digest.push(sum.to_bits());
            digest.push(commands.to_bits());
        }
        Ok(digest)
    }
}
