--- iskra integration for yazi (26.9 or later): publishes `cwd` and `hovered` on yazi's pane and
--- serves `cd` and `show` there, for `iskra pane state` and `iskra pane call` (ADR-0030).
---
--- Copy or link this directory to `~/.config/yazi/plugins/iskra.yazi`, and in
--- `~/.config/yazi/init.lua`:
---
---     require("iskra"):setup()
---
--- The methods are not called `open` and `reveal`: iskra sends files meant for the tab's editor
--- to a pane that serves those.

-- $PPID is yazi, and yazi sets $YAZI_ID for the commands it starts.
local SERVE = [[iskra pane serve --while-pid "$PPID" --state cwd --state hovered \
  --method cd:"Go to a directory" --schema cd='{"path":"string"}' \
  --exec "ya emit-to $YAZI_ID cd {path}" \
  --method show:"Move the cursor to a file" --schema show='{"path":"string"}' \
  --exec "ya emit-to $YAZI_ID reveal {path}"]]

local function run(command)
	ya.emit("shell", { command, orphan = true })
end

local function publish()
	local folder = cx.active.current
	local hovered = folder.hovered and tostring(folder.hovered.url) or ""
	run("iskra pane set-state cwd=" .. ya.quote(tostring(folder.cwd)) .. " hovered=" .. ya.quote(hovered))
end

local function setup()
	if not os.getenv("ISKRA_PANE") then
		return
	end
	ps.sub("cd", publish)
	ps.sub("hover", publish)
	run(SERVE)
end

return { setup = setup }
