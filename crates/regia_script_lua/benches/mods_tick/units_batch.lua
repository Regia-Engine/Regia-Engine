-- The units of units.lua with batch calls: one call reads every position, one writes them, and the steering runs on plain numbers.
local units, state, marks = {}, {}, {}
local at, goals = {}, {}

function on_start()
  for i = 1, COUNT do
    units[i] = regia.spawn("unit", regia.vec3(i * 3, 0, LANE * 5))
    state[i] = { goal = i % 8 + 1, cool = i % 7, heat = 0 }
  end
  for k = 1, 8 do marks[k] = regia.find("mark" .. k) end
end

local next_at = {}

function on_tick(dt)
  regia.positions(units, at)
  regia.positions(marks, goals)
  local sqrt = math.sqrt
  for i = 1, COUNT do
    local s, b = state[i], i * 3
    local x, y, z = at[b - 2], at[b - 1], at[b]
    local px, py, pz = 0, 0, 0
    for n = 1, NEAR do
      local o = ((i + n - 1) % COUNT + 1) * 3
      local ax, ay, az = x - at[o - 2], y - at[o - 1], z - at[o]
      local far = sqrt(ax * ax + ay * ay + az * az)
      if far > 0.01 and far < 6 then
        local w = 1 / (far * far)
        px, py, pz = px + ax * w, py + ay * w, pz + az * w
      end
    end
    local g = s.goal * 3
    local tx, ty, tz = goals[g - 2] - x, goals[g - 1] - y, goals[g] - z
    local long = sqrt(tx * tx + ty * ty + tz * tz)
    if long < 2 then s.goal = math.random(1, 8) end
    local k4 = long > 0 and 4 / long or 0
    for k = 1, THINK do s.heat = (s.heat * 31 + k) % 1009 end
    s.cool = s.cool > 0 and s.cool - 1 or 7
    next_at[b - 2] = x + (tx * k4 + px * 2) * dt
    next_at[b - 1] = y + (ty * k4 + py * 2) * dt
    next_at[b] = z + (tz * k4 + pz * 2) * dt
  end
  regia.set_positions(units, next_at)
end
