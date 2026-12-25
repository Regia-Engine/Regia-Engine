// SPDX-License-Identifier: MPL-2.0
//! The Lua side of a world operation (ADR-16075). `e:position()` and its siblings are small Lua
//! closures that hand their arguments to the running call's dispatcher, so one operation crosses
//! into Rust once. A Rust method would cross twice: into the method, and from it back through Lua to
//! the dispatcher, which borrows the world for this call only and cannot be stored anywhere else.

use mlua::{Function, IntoLua, Lua, Table, Value};

use super::WorldOp;
use crate::value::EntityHandle;

/// Registry key of the function that makes an entity method.
const METHOD_KEY: &str = "regia.world_method";
/// Registry key of `regia.find`.
const FIND_KEY: &str = "regia.world_find";
/// Registry key of the one-slot table that holds the running call's dispatcher.
const SLOT_KEY: &str = "regia.world_slot";

/// `slot` is an upvalue, which a script cannot reach without the `debug` library. `miss` answers
/// outside a call, where no world is lent.
const STUBS: &str = "\
local slot, find = ...
return function(op, miss)
  return function(self, a, b, c)
    local host = slot[1]
    if host then return host(op, self, a, b, c) end
    return miss
  end
end, function(name)
  local host = slot[1]
  if host then return host(find, nil, name) end
end";

/// Makes the dispatcher slot, `regia.find` and the entity methods. Runs before the instruction hook
/// is set: the stubs are the host's, and building them must not spend a mod's budget.
pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    let slot = lua.create_table()?;
    lua.set_named_registry_value(SLOT_KEY, &slot)?;
    let (method, find): (Function, Function) = lua
        .load(STUBS)
        .set_name("=regia")
        .call((slot, WorldOp::Find as u8))?;
    lua.set_named_registry_value(METHOD_KEY, method)?;
    lua.set_named_registry_value(FIND_KEY, find)?;
    // The first handle of a state builds the metatable that holds the entity methods.
    lua.create_userdata(EntityHandle(0)).map(drop)
}

/// The slot of the running call's dispatcher.
pub(super) fn slot(lua: &Lua) -> mlua::Result<Table> {
    lua.named_registry_value(SLOT_KEY)
}

/// `regia.find(name)`.
pub(super) fn find(lua: &Lua) -> mlua::Result<Function> {
    lua.named_registry_value(FIND_KEY)
}

/// An entity method as a script sees it: converts into the Lua closure that performs the operation.
pub(crate) struct EntityMethod(pub(crate) WorldOp);

impl IntoLua for EntityMethod {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let maker: Function = lua.named_registry_value(METHOD_KEY)?;
        maker.call((self.0 as u8, self.0.miss()))
    }
}
