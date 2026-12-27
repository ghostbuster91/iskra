-- The part of `require("iskra")` that waits: creating tabs and panes, talking to panes, asking
-- the user. An action runs in a coroutine of its own; a function here hands the GUI a request
-- by yielding it, and the GUI resumes the coroutine with the answer, so the GUI never blocks
-- on the daemon or on the user. Requests are built and checked in Rust (`host`), which returns
-- either the request or `nil, message`; the GUI answers with `true, results...` or
-- `false, message`. User code has no `coroutine` library, so every yield of an action is one
-- of these.
local host, iskra, Pane, Tab, yield, isyieldable = ...
local error, tostring, pack, unpack = error, tostring, table.pack, table.unpack
local setmetatable = setmetatable

local function wait(name, build)
  return function(...)
    if not isyieldable() then
      error(
        name
          .. " can only be called while an action runs (not while the config loads, nor in "
          .. "callbacks such as table.sort's)",
        2
      )
    end
    local request, problem = build(...)
    if request == nil then
      error(name .. ": " .. problem, 2)
    end
    local answer = pack(yield(request))
    if not answer[1] then
      error(name .. ": " .. tostring(answer[2]), 2)
    end
    return unpack(answer, 2, answer.n)
  end
end

local pane = {}
Pane.__index = pane
pane.split = wait("pane:split", host.split)
pane.send = wait("pane:send", host.send)
pane.capture = wait("pane:capture", host.capture)
pane.caps = wait("pane:caps", host.caps)
pane.state = wait("pane:state", host.state)
pane.set_state = wait("pane:set_state", host.set_state)
pane.clear_state = wait("pane:clear_state", host.clear_state)
pane.call = wait("pane:call", host.call)
pane.focus = wait("pane:focus", host.focus)
pane.close = wait("pane:close", host.close)
Pane.__tostring = function(p)
  return "Pane(" .. tostring(p.id) .. ")"
end

local tab = {}
Tab.__index = tab
tab.rename = wait("tab:rename", host.rename_tab)
tab.close = wait("tab:close", host.close_tab)
Tab.__tostring = function(t)
  return "Tab(" .. tostring(t.id) .. ")"
end

iskra.new_session = wait("iskra.new_session", host.new_session)
iskra.new_tab = wait("iskra.new_tab", host.new_tab)
iskra.popup = wait("iskra.popup", host.popup)
iskra.close_popup = wait("iskra.close_popup", host.close_popup)
iskra.overview = wait("iskra.overview", host.overview)
iskra.set_theme = wait("iskra.set_theme", host.set_theme)
iskra.set_session_cwd = wait("iskra.set_session_cwd", host.set_session_cwd)
iskra.wait = wait("iskra.wait", host.wait)
local open_events = wait("iskra.events", host.open_events)
local next_event = wait("iskra.events", host.next_event)
local close_events = wait("iskra.events", host.close_events)
iskra.events = function(opts)
  local sub_id = open_events(opts)
  -- The fourth value of a generic `for` is closed when the loop ends, by `break` too.
  local on_leave = setmetatable({}, {
    __close = function()
      close_events(sub_id)
    end,
  })
  return function()
    return next_event(sub_id)
  end, nil, nil, on_leave
end
iskra.open = wait("iskra.open", host.open)
iskra.ui = {
  input = wait("iskra.ui.input", host.input),
  pick = wait("iskra.ui.pick", host.pick),
}
