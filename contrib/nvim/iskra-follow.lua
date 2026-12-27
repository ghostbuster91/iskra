-- Drop-in Neovim follow-mode + structured pane capability shim for `iskra`.
--
-- Features:
--   * `:IskraFollow`    — toggle follow mode (`vim.g.iskra_follow`)
--   * `:IskraFollowOn`  — enable follow mode
--   * `:IskraFollowOff` — disable follow mode (loaded buffers still `:checktime` on agent edits)
--   * `IskraFollowFlash` highlight group (default links to `DiffAdd`; override in your colorscheme)
--   * `M.statusline()` helper for statuslines (e.g. lualine)
--   * Structured pane capabilities (ADR-0030) when running inside an iskra pane (`$ISKRA_PANE`):
--       - Publishes live JSON state on `$ISKRA_PANE` (`editor`, `file`, `cursor`, `follow`,
--         `modified`, `filetype`, `diagnostics`) over one persistent `iskra pane serve` bridge
--         with zero process spawning per cursor/buffer event.
--       - Registers RPC methods: `open`, `reveal`, `selection`, `buffers`, `diagnostics`.
--         `iskra editor reveal` and agents call these directly (locally and over `iskra remote`),
--         while stock Neovim without this shim still falls back to `iskra-nvim`.
--
-- Usage (e.g. in your init.lua):
--   dofile("/path/to/iskra/contrib/nvim/iskra-follow.lua").setup({
--     enabled = false,       -- start off; toggle with :IskraFollow
--     flash_ms = 1500,       -- transient line-flash duration in ms (0 disables auto-clear)
--     keymap = nil,          -- e.g. "<leader>if" to toggle follow mode
--     notify = true,         -- show a notification when toggling
--     caps = true,           -- run `iskra pane serve` bridge when $ISKRA_PANE is set
--     iskra = "iskra",       -- `iskra` binary name or path
--     state_debounce_ms = 120,
--   })

local M = {
  notify = true,
  caps = true,
  iskra = "iskra",
  state_debounce_ms = 120,
}

local uv = vim.uv or vim.loop

local bridge = {
  job_id = nil,
  timer = nil,
  buf = "",
  last_state_json = nil,
}

-- What `current_state` publishes, cleared when Neovim or the bridge ends.
local STATE_KEYS = { "editor", "file", "cursor", "follow", "modified", "filetype", "diagnostics" }

local SEVERITY_NAMES = {
  [vim.diagnostic.severity.ERROR] = "error",
  [vim.diagnostic.severity.WARN] = "warn",
  [vim.diagnostic.severity.INFO] = "info",
  [vim.diagnostic.severity.HINT] = "hint",
}

local function define_highlight(opts)
  local hl = opts and opts.highlight or { link = "DiffAdd", default = true }
  vim.api.nvim_set_hl(0, "IskraFollowFlash", hl)
end

local function normalize_path(path)
  if not path or path == "" then
    return ""
  end
  local full = vim.fn.fnamemodify(path, ":p")
  if vim.fs and vim.fs.normalize then
    -- A `$name` in a file name is part of it.
    return vim.fs.normalize(full, { expand_env = false })
  end
  return full
end

local function is_normal_win(win)
  if not vim.api.nvim_win_is_valid(win) then
    return false
  end
  if vim.api.nvim_win_get_config(win).relative ~= "" then
    return false
  end
  local b = vim.api.nvim_win_get_buf(win)
  local bt = vim.bo[b].buftype
  return bt == "" or bt == "acwrite"
end

local function find_loaded_buf(abs)
  for _, b in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_loaded(b) then
      local name = vim.api.nvim_buf_get_name(b)
      if name == abs or normalize_path(name) == abs then
        return b
      end
    end
  end
  return -1
end

local function in_iskra()
  return vim.env.ISKRA_PANE ~= nil and vim.env.ISKRA_PANE ~= ""
end

local function send_bridge(payload)
  if not bridge.job_id or bridge.job_id <= 0 then
    return false
  end
  local ok, encoded = pcall(vim.json.encode, payload)
  if not ok then
    return false
  end
  local sent = pcall(vim.fn.chansend, bridge.job_id, encoded .. "\n")
  return sent
end

local function collect_state()
  local cur_win = vim.api.nvim_get_current_win()
  local win = is_normal_win(cur_win) and cur_win or nil
  if not win then
    for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if is_normal_win(w) then
        win = w
        break
      end
    end
  end
  win = win or cur_win
  local buf = vim.api.nvim_win_get_buf(win)
  local name = vim.api.nvim_buf_get_name(buf)
  local file = ""
  if vim.bo[buf].buftype == "" or vim.bo[buf].buftype == "acwrite" then
    file = normalize_path(name)
  end
  local pos = vim.api.nvim_win_get_cursor(win)
  local diags = vim.diagnostic.get(buf)
  local errors, warnings = 0, 0
  for _, d in ipairs(diags) do
    if d.severity == vim.diagnostic.severity.ERROR then
      errors = errors + 1
    elseif d.severity == vim.diagnostic.severity.WARN then
      warnings = warnings + 1
    end
  end
  return {
    editor = "nvim",
    file = file,
    cursor = { line = pos[1], col = pos[2] + 1 },
    follow = M.is_enabled(),
    modified = vim.bo[buf].modified and true or false,
    filetype = vim.bo[buf].filetype or "",
    diagnostics = { errors = errors, warnings = warnings },
  }
end

local function push_state(force)
  if not bridge.job_id or bridge.job_id <= 0 then
    return
  end
  local state = collect_state()
  local ok, encoded = pcall(vim.json.encode, state)
  if not ok then
    return
  end
  if not force and encoded == bridge.last_state_json then
    return
  end
  bridge.last_state_json = encoded
  send_bridge({ type = "set_state", state = state })
end

local function schedule_state_push()
  if not bridge.job_id or bridge.job_id <= 0 then
    return
  end
  local ms = tonumber(M.state_debounce_ms) or 120
  if ms <= 0 or not uv or not uv.new_timer then
    vim.schedule(function()
      push_state(false)
    end)
    return
  end
  if not bridge.timer then
    bridge.timer = uv.new_timer()
  end
  bridge.timer:stop()
  bridge.timer:start(ms, 0, vim.schedule_wrap(function()
    push_state(false)
  end))
end

local function rpc_open(params)
  if type(params) ~= "table" or type(params.path) ~= "string" or params.path == "" then
    return nil, "invalid_params", "`open` requires a non-empty `path` string"
  end
  local abs = normalize_path(params.path)
  local line = tonumber(params.line) or 0
  local col = tonumber(params.col) or 0

  if vim.api.nvim_win_get_config(0).relative ~= "" then
    for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_win_get_config(win).relative == "" then
        vim.api.nvim_set_current_win(win)
        break
      end
    end
  end

  local ok, err = pcall(vim.cmd.edit, vim.fn.fnameescape(abs))
  if not ok then
    return nil, "edit_failed", tostring(err)
  end
  if line > 0 then
    local last = math.max(vim.api.nvim_buf_line_count(0), 1)
    local target_line = math.min(math.floor(line), last)
    local target_col = math.max(math.floor(col) - 1, 0)
    pcall(vim.api.nvim_win_set_cursor, 0, { target_line, target_col })
    pcall(vim.cmd, "normal! zz")
  end
  pcall(vim.cmd, "redraw")
  push_state(false)
  local pos = vim.api.nvim_win_get_cursor(0)
  return {
    opened = true,
    path = abs,
    line = pos[1],
    col = pos[2] + 1,
  }
end

local function rpc_reveal(params)
  if type(params) ~= "table" or type(params.path) ~= "string" or params.path == "" then
    return nil, "invalid_params", "`reveal` requires a non-empty `path` string"
  end
  local abs = normalize_path(params.path)
  local start_line = math.max(0, math.floor(tonumber(params.start_line) or tonumber(params.line) or 0))
  local end_line = math.max(0, math.floor(tonumber(params.end_line) or start_line))
  local flash = params.flash == true
  local force = params.force == true

  local bufnr = find_loaded_buf(abs)
  local checked_time = false
  if bufnr ~= -1 and not vim.bo[bufnr].modified then
    pcall(vim.cmd, "silent! checktime " .. bufnr)
    checked_time = true
  end

  local follow_enabled = M.is_enabled()
  if not force and not follow_enabled then
    return {
      revealed = false,
      checked_time = checked_time,
      follow = false,
      path = abs,
    }
  end

  if type(_G._iskra_follow_reveal) == "function" then
    local ok, err = pcall(_G._iskra_follow_reveal, abs, start_line, end_line, flash)
    if not ok then
      return nil, "reveal_hook_error", tostring(err)
    end
    push_state(false)
    return {
      revealed = true,
      checked_time = checked_time,
      follow = follow_enabled,
      path = abs,
      start_line = start_line,
      end_line = end_line,
    }
  end

  local mode = vim.api.nvim_get_mode().mode
  if mode ~= "n" then
    return {
      revealed = false,
      checked_time = checked_time,
      follow = follow_enabled,
      reason = "not_normal_mode",
      path = abs,
    }
  end

  local target_win = nil
  if bufnr ~= -1 then
    for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_win_get_config(win).relative == "" and vim.api.nvim_win_get_buf(win) == bufnr then
        target_win = win
        break
      end
    end
  end

  if not target_win then
    local cur = vim.api.nvim_get_current_win()
    if is_normal_win(cur) then
      target_win = cur
    else
      for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
        if is_normal_win(win) then
          target_win = win
          break
        end
      end
    end
  end

  if not target_win then
    return {
      revealed = false,
      checked_time = checked_time,
      follow = follow_enabled,
      reason = "no_normal_window",
      path = abs,
    }
  end

  local cur_buf = vim.api.nvim_win_get_buf(target_win)
  if cur_buf ~= bufnr and vim.bo[cur_buf].modified and not vim.o.hidden then
    return {
      revealed = false,
      checked_time = checked_time,
      follow = follow_enabled,
      reason = "buffer_modified",
      path = abs,
    }
  end

  local revealed = false
  local final_s, final_e = start_line, end_line
  vim.api.nvim_win_call(target_win, function()
    if vim.api.nvim_win_get_buf(target_win) ~= bufnr then
      if not pcall(vim.cmd, { cmd = "edit", args = { vim.fn.fnameescape(abs) }, mods = { silent = true } }) then
        return
      end
      if normalize_path(vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(target_win))) ~= abs then
        return
      end
    end
    local target_buf = vim.api.nvim_win_get_buf(target_win)
    local last = math.max(vim.api.nvim_buf_line_count(target_buf), 1)
    revealed = true
    if start_line > 0 then
      local s = math.min(start_line, last)
      local e = end_line >= start_line and math.min(end_line, last) or s
      final_s, final_e = s, e
      pcall(vim.api.nvim_win_set_cursor, target_win, { s, 0 })
      pcall(vim.cmd, "normal! zz")
      if flash then
        local ns = vim.api.nvim_create_namespace("iskra_follow")
        vim.api.nvim_buf_clear_namespace(target_buf, ns, 0, -1)
        local hl = "IncSearch"
        local ok, def = pcall(vim.api.nvim_get_hl, 0, { name = "IskraFollowFlash" })
        if ok and type(def) == "table" and next(def) ~= nil then
          hl = "IskraFollowFlash"
        end
        for row = s - 1, e - 1 do
          pcall(vim.api.nvim_buf_set_extmark, target_buf, ns, row, 0, {
            line_hl_group = hl,
            priority = 200,
          })
        end
        local gen = (vim.b[target_buf].iskra_follow_gen or 0) + 1
        vim.b[target_buf].iskra_follow_gen = gen
        local ms = tonumber(vim.g.iskra_follow_flash_ms) or 1500
        if ms > 0 then
          vim.defer_fn(function()
            if vim.api.nvim_buf_is_valid(target_buf) and vim.b[target_buf].iskra_follow_gen == gen then
              vim.api.nvim_buf_clear_namespace(target_buf, ns, 0, -1)
            end
          end, ms)
        end
      end
    end
  end)
  pcall(vim.cmd, "redraw")
  push_state(false)
  return {
    revealed = revealed,
    checked_time = checked_time,
    follow = follow_enabled,
    path = abs,
    start_line = final_s,
    end_line = final_e,
  }
end

local function rpc_selection(params)
  local mode = vim.fn.mode()
  local is_visual = mode == "v" or mode == "V" or mode == "\22"
  local buf = vim.api.nvim_get_current_buf()
  local path = normalize_path(vim.api.nvim_buf_get_name(buf))
  local l1, l2, lines
  if is_visual then
    local from, to = vim.fn.getpos("v"), vim.fn.getpos(".")
    l1, l2 = math.min(from[2], to[2]), math.max(from[2], to[2])
    if vim.fn.exists("*getregion") == 1 then
      lines = vim.fn.getregion(from, to, { type = mode })
    else
      lines = vim.api.nvim_buf_get_lines(buf, l1 - 1, l2, false)
    end
  elseif type(params) == "table" and params.last_visual == true then
    local from, to = vim.fn.getpos("'<"), vim.fn.getpos("'>")
    if from[2] > 0 and to[2] > 0 then
      l1, l2 = math.min(from[2], to[2]), math.max(from[2], to[2])
      lines = vim.api.nvim_buf_get_lines(buf, l1 - 1, l2, false)
    end
  end
  if not lines then
    local row = vim.api.nvim_win_get_cursor(0)[1]
    l1, l2 = row, row
    lines = vim.api.nvim_buf_get_lines(buf, row - 1, row, false)
  end
  return {
    path = path,
    start_line = l1,
    end_line = l2,
    visual = is_visual,
    text = table.concat(lines, "\n"),
  }
end

local function rpc_buffers()
  local cur = vim.api.nvim_get_current_buf()
  local out = {}
  for _, b in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_loaded(b) and vim.bo[b].buflisted then
      local raw = vim.api.nvim_buf_get_name(b)
      table.insert(out, {
        buf = b,
        path = normalize_path(raw),
        name = raw ~= "" and vim.fn.fnamemodify(raw, ":.") or "",
        modified = vim.bo[b].modified and true or false,
        current = b == cur,
        lines = vim.api.nvim_buf_line_count(b),
        filetype = vim.bo[b].filetype or "",
      })
    end
  end
  return out
end

local function rpc_diagnostics(params)
  local all = type(params) == "table" and params.all == true
  local diags = vim.diagnostic.get(all and nil or 0)
  local out = {}
  local limit = 200
  for i, d in ipairs(diags) do
    if i > limit then
      break
    end
    local path = ""
    if d.bufnr and vim.api.nvim_buf_is_valid(d.bufnr) then
      path = normalize_path(vim.api.nvim_buf_get_name(d.bufnr))
    end
    table.insert(out, {
      path = path,
      line = (d.lnum or 0) + 1,
      col = (d.col or 0) + 1,
      severity = SEVERITY_NAMES[d.severity] or "info",
      message = d.message or "",
      source = d.source or "",
    })
  end
  return out
end

local RPC_HANDLERS = {
  open = rpc_open,
  reveal = rpc_reveal,
  selection = rpc_selection,
  buffers = rpc_buffers,
  diagnostics = rpc_diagnostics,
}

local function handle_rpc_call(msg)
  local handler = RPC_HANDLERS[msg.method]
  if not handler then
    send_bridge({
      id = msg.id,
      code = "unknown_method",
      error = "unsupported method: " .. tostring(msg.method),
    })
    return
  end
  local call_ok, result, err_code, err_msg = pcall(handler, msg.params)
  if not call_ok then
    send_bridge({
      id = msg.id,
      code = "handler_error",
      error = tostring(result),
    })
  elseif err_code then
    send_bridge({
      id = msg.id,
      code = err_code,
      error = err_msg or err_code,
    })
  else
    send_bridge({
      id = msg.id,
      result = result,
    })
  end
end

-- Several lines come at once after Neovim was stopped (Ctrl+Z). A call whose caller has given up by
-- then is not carried out: the file was opened in another way.
local function handle_rpc_lines(lines)
  local calls, cancelled = {}, {}
  for _, line in ipairs(lines) do
    local ok, msg = pcall(vim.json.decode, line)
    if ok and type(msg) == "table" and type(msg.id) == "number" then
      if msg.type == "call" then
        table.insert(calls, msg)
      elseif msg.type == "cancel" then
        cancelled[msg.id] = true
      end
    end
  end
  for _, msg in ipairs(calls) do
    if not cancelled[msg.id] then
      handle_rpc_call(msg)
    end
  end
end

local function stop_bridge()
  if bridge.timer then
    bridge.timer:stop()
    bridge.timer:close()
    bridge.timer = nil
  end
  if bridge.job_id and bridge.job_id > 0 then
    -- At the end of its input the bridge clears what it published. Neovim must not kill it before.
    pcall(vim.fn.chanclose, bridge.job_id, "stdin")
    local ok, ended = pcall(vim.fn.jobwait, { bridge.job_id }, 500)
    if not ok or ended[1] == -1 then
      pcall(vim.fn.jobstop, bridge.job_id)
    end
  end
  bridge.job_id = nil
  bridge.buf = ""
  bridge.last_state_json = nil
end

local function start_bridge(group)
  stop_bridge()
  if not M.caps or not in_iskra() then
    return
  end
  if vim.fn.executable(M.iskra) ~= 1 then
    return
  end
  local cmd = {
    M.iskra,
    "pane",
    "serve",
    "--method",
    "open:Open a file at an optional line and column",
    "--schema",
    'open={"type":"object","properties":{"path":{"type":"string"},"line":{"type":"integer"},"col":{"type":"integer"}},"required":["path"]}',
    "--method",
    "reveal:Checktime a file and reveal a line range when follow mode or force is set",
    "--schema",
    'reveal={"type":"object","properties":{"path":{"type":"string"},"start_line":{"type":"integer"},"end_line":{"type":"integer"},"flash":{"type":"boolean"},"force":{"type":"boolean"}},"required":["path"]}',
    "--method",
    "selection:Return the current visual selection or current line with file path",
    "--schema",
    'selection={"type":"object","properties":{"last_visual":{"type":"boolean"}}}',
    "--method",
    "buffers:List loaded listed buffers",
    "--method",
    "diagnostics:Return diagnostics for the current buffer or all buffers",
    "--schema",
    'diagnostics={"type":"object","properties":{"all":{"type":"boolean"}}}',
  }
  vim.list_extend(cmd, { "--while-pid", tostring(vim.fn.getpid()) })
  for _, key in ipairs(STATE_KEYS) do
    vim.list_extend(cmd, { "--state", key })
  end
  bridge.buf = ""
  local job_id = vim.fn.jobstart(cmd, {
    stdout_buffered = false,
    on_stdout = function(_, data)
      if not data then
        return
      end
      local lines = {}
      for i, chunk in ipairs(data) do
        if i == 1 then
          bridge.buf = bridge.buf .. chunk
        else
          if bridge.buf ~= "" then
            table.insert(lines, bridge.buf)
          end
          bridge.buf = chunk
        end
      end
      if #lines > 0 then
        vim.schedule(function()
          handle_rpc_lines(lines)
        end)
      end
    end,
    on_exit = function(id)
      if bridge.job_id == id then
        bridge.job_id = nil
        bridge.last_state_json = nil
      end
    end,
  })
  if type(job_id) ~= "number" or job_id <= 0 then
    return
  end
  bridge.job_id = job_id

  vim.api.nvim_create_autocmd({
    "BufEnter",
    "BufWritePost",
    "CursorMoved",
    "DiagnosticChanged",
    "ModeChanged",
    "TextChanged",
    "TextChangedI",
  }, {
    group = group,
    callback = schedule_state_push,
  })

  vim.api.nvim_create_autocmd("VimLeavePre", {
    group = group,
    callback = stop_bridge,
  })

  vim.schedule(function()
    push_state(true)
  end)
end

function M.is_enabled()
  local v = vim.g.iskra_follow
  return v == true
    or (type(v) == "number" and v ~= 0)
    or (type(v) == "string" and v ~= "" and v ~= "0" and v ~= "false" and v ~= "off")
end

local function set_enabled(on, silent)
  vim.g.iskra_follow = on and true or false
  push_state(false)
  if not silent and M.notify then
    vim.notify(
      on and "iskra follow: on" or "iskra follow: off",
      vim.log.levels.INFO,
      { title = "iskra" }
    )
  end
end

function M.enable()
  set_enabled(true, false)
end

function M.disable()
  set_enabled(false, false)
end

function M.toggle()
  set_enabled(not M.is_enabled(), false)
end

--- Statusline snippet (returns `""` when follow mode is off).
function M.statusline(label)
  if M.is_enabled() then
    return label or "[follow]"
  end
  return ""
end

--- Force an immediate structured state push when the `iskra pane serve` bridge is running.
function M.sync_state()
  push_state(true)
end

--- Stop the background `iskra pane serve` bridge (useful in tests or config reloads).
function M.stop()
  stop_bridge()
end

function M.setup(opts)
  opts = opts or {}
  if opts.notify ~= nil then
    M.notify = opts.notify
  end
  if opts.caps ~= nil then
    M.caps = opts.caps
  end
  if opts.iskra ~= nil then
    M.iskra = opts.iskra
  end
  if opts.state_debounce_ms ~= nil then
    M.state_debounce_ms = opts.state_debounce_ms
  end
  if opts.flash_ms ~= nil then
    vim.g.iskra_follow_flash_ms = opts.flash_ms
  elseif vim.g.iskra_follow_flash_ms == nil then
    vim.g.iskra_follow_flash_ms = 1500
  end
  if opts.enabled ~= nil then
    set_enabled(opts.enabled, true)
  elseif vim.g.iskra_follow == nil then
    vim.g.iskra_follow = false
  end

  define_highlight(opts)
  local group = vim.api.nvim_create_augroup("IskraFollow", { clear = true })
  vim.api.nvim_create_autocmd("ColorScheme", {
    group = group,
    callback = function()
      define_highlight(opts)
    end,
  })

  vim.api.nvim_create_user_command("IskraFollow", function()
    M.toggle()
  end, { desc = "Toggle iskra Neovim follow mode" })

  vim.api.nvim_create_user_command("IskraFollowOn", function()
    M.enable()
  end, { desc = "Enable iskra Neovim follow mode" })

  vim.api.nvim_create_user_command("IskraFollowOff", function()
    M.disable()
  end, { desc = "Disable iskra Neovim follow mode" })

  if opts.keymap then
    vim.keymap.set("n", opts.keymap, M.toggle, { desc = "Toggle iskra follow mode" })
  end

  start_bridge(group)
end

return M
