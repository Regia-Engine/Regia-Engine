-- One mod's units: each keeps apart from its neighbours and walks to a goal mark, one handle call per read and write.
local units, state, marks = {}, {}, {}

function on_start()
  for i = 1, COUNT do
    units[i] = regia.spawn("unit", regia.vec3(i * 3, 0, LANE * 5))
    state[i] = { goal = i % 8 + 1, cool = i % 7, heat = 0 }
  end
  for k = 1, 8 do marks[k] = regia.find("mark" .. k) end
end

function on_tick(dt)
  for i = 1, COUNT do
    local unit, s = units[i], state[i]
    local p = unit:position()
    local push = regia.vec3(0, 0, 0)
    for n = 1, NEAR do
      local away = p - units[(i + n - 1) % COUNT + 1]:position()
      local far = away:length()
      if far > 0.01 and far < 6 then push = push + away / (far * far) end
    end
    local to = marks[s.goal]:position() - p
    if to:length() < 2 then s.goal = math.random(1, 8) end
    local step = to:normalized() * 4 + push * 2
    for k = 1, THINK do s.heat = (s.heat * 31 + k) % 1009 end
    s.cool = s.cool > 0 and s.cool - 1 or 7
    unit:set_position(p + step * dt)
  end
end
