-- Drop-in Neovim <-> `iskra` AI agent bridge (companion for `claudecode.nvim` / terminal agents).
--
-- Provides:
--   * `:IskraAgentSplit`  — open or focus an agent split beside Neovim
--   * `:IskraAgentPopup`  — open a floating `iskra` PTY popup running the configured agent
--   * `:IskraSendSelection` — send current file path + visual selection (or line) to the agent pane
--   * `:IskraStatus`      — show live `iskra status` across all sessions/worktrees
--
-- Pair with `iskra-follow.lua` to also expose live editor state (`file`, `cursor`, `diagnostics`)
-- and RPC methods (`open`, `reveal`, `selection`, `buffers`, `diagnostics`) via `iskra pane`.
--
-- Usage:
--   dofile("/path/to/iskra/contrib/nvim/claudecode-iskra.lua").setup({ agent = "claude" })

local M = {
  iskra = "iskra",
  agent = "claude",
  split_ratio = 0.60,
  agent_pane = nil,
}

local function in_iskra()
  return vim.env.ISKRA_PANE ~= nil and vim.env.ISKRA_PANE ~= ""
end

-- How long an agent that was just started may take until text can be pasted into it.
local START_TIMEOUT_MS = 30000
local RETRY_MS = 250

local function iskra_exec(args)
  local cmd = { M.iskra }
  vim.list_extend(cmd, args)
  local out = vim.fn.system(cmd)
  return vim.v.shell_error == 0, vim.trim(out)
end

local function find_live_agent_pane()
  local ok, raw = iskra_exec({ "layout", "--json" })
  if not ok or raw == "" then
    return nil
  end
  local dec_ok, layout = pcall(vim.json.decode, raw)
  if not dec_ok or type(layout) ~= "table" or type(layout.panes) ~= "table" then
    return nil
  end
  local my_pane = tonumber(vim.env.ISKRA_PANE)
  if M.agent_pane then
    for _, p in ipairs(layout.panes) do
      if p.id == M.agent_pane then
        return M.agent_pane
      end
    end
    M.agent_pane = nil
  end
  for _, p in ipairs(layout.panes) do
    if p.id ~= my_pane then
      local proc = (type(p.process) == "string" and p.process or ""):lower()
      local has_agent = p.agent ~= nil and p.agent ~= vim.NIL
      if proc:find(M.agent:lower(), 1, true) or has_agent then
        M.agent_pane = p.id
        return p.id
      end
    end
  end
  return nil
end

function M.open_or_focus_split()
  if not in_iskra() then
    vim.notify("iskra: not running inside an iskra pane", vim.log.levels.WARN)
    return
  end
  local existing = find_live_agent_pane()
  if existing then
    iskra_exec({ "focus", tostring(existing) })
    return existing
  end
  local ok, out = iskra_exec({
    "split", "-h", "--ratio", tostring(M.split_ratio), "--", M.agent,
  })
  if ok then
    M.agent_pane = tonumber(out)
    return M.agent_pane
  end
  vim.notify("iskra split failed: " .. out, vim.log.levels.ERROR)
  return nil
end

function M.open_popup()
  if not in_iskra() then
    vim.notify("iskra: not running inside an iskra pane", vim.log.levels.WARN)
    return
  end
  iskra_exec({ "popup", "--width", "85", "--height", "82", "--", M.agent })
end

function M.send_context(line1, line2)
  if not in_iskra() then
    vim.notify("iskra: not running inside an iskra pane", vim.log.levels.WARN)
    return
  end
  -- Absolute: the agent may work in another directory than Neovim.
  local file = vim.api.nvim_buf_get_name(0)
  local shown = vim.fn.expand("%:.")
  local lines = vim.api.nvim_buf_get_lines(0, line1 - 1, line2, false)
  local snippet = table.concat(lines, "\n")
  local max_ticks = 2
  for run in snippet:gmatch("`+") do
    if #run > max_ticks then
      max_ticks = #run
    end
  end
  local fence = string.rep("`", max_ticks + 1)
  local payload = string.format("%s\n%s\n%s\n", fence, snippet, fence)
  if file ~= "" then
    payload = string.format("@%s:%d-%d\n%s", file, line1, line2, payload)
  end

  local pane = find_live_agent_pane()
  local started = pane == nil
  pane = pane or M.open_or_focus_split()
  if not pane then
    return
  end
  local deadline = vim.uv.now() + (started and START_TIMEOUT_MS or 0)
  local function send()
    local ok, out = iskra_exec({ "send", "--bracketed", tostring(pane), "--", payload })
    if ok then
      vim.notify(string.format("Sent %s:%d-%d to iskra pane %d", shown, line1, line2, pane))
    elseif out:find("bracketed paste", 1, true) and vim.uv.now() < deadline then
      -- The agent has not got as far as reading its input.
      vim.defer_fn(send, RETRY_MS)
    else
      vim.notify("iskra send failed: " .. out, vim.log.levels.WARN)
    end
  end
  send()
end

function M.setup(opts)
  opts = opts or {}
  if opts.iskra then M.iskra = opts.iskra end
  if opts.agent then M.agent = opts.agent end
  if opts.split_ratio then M.split_ratio = opts.split_ratio end

  vim.api.nvim_create_user_command("IskraAgentSplit", function()
    M.open_or_focus_split()
  end, { desc = "Open or focus AI agent split pane in iskra" })

  vim.api.nvim_create_user_command("IskraAgentPopup", function()
    M.open_popup()
  end, { desc = "Open floating AI agent popup in iskra" })

  vim.api.nvim_create_user_command("IskraSendSelection", function(cmd)
    M.send_context(cmd.line1, cmd.line2)
  end, { range = true, desc = "Send file range to iskra agent pane" })

  vim.api.nvim_create_user_command("IskraStatus", function()
    local _, out = iskra_exec({ "status" })
    vim.notify(out, vim.log.levels.INFO, { title = "iskra status" })
  end, { desc = "Show iskra workspace and agent statuses" })
end

return M
