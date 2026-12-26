-- Annotate an agent's replies line by line in Neovim, then send every note back in one paste.
--
-- The replies are the clean Markdown the agent reported (`iskra turns`), not the TUI's rows, so
-- your own Markdown rendering (render-markdown.nvim, …) and motions apply. The notes arrive in
-- the agent's prompt in the same shape as copy mode's notes (`docs/workflows.md` §3.9):
--
--   Notes on your reply:
--
--   1. > Drop the old table after the migration.
--      keep it until the backfill is verified
--
-- Run it from an iskra key. iskra starts the command in a popup and sets $ISKRA_SOURCE_PANE to
-- the pane that had the focus, which is the agent the notes go back to:
--
--   # config.toml, with setup() in your Neovim config:
--   [commands.annotate]
--   run = ["nvim", "-c", "IskraAnnotate"]
--   [keys.leader_bindings]
--   r = "run:annotate"
--
--   # or without it:
--   run = ["nvim", "-c", "lua dofile('/path/to/iskra/contrib/nvim/iskra-annotate.lua').open()"]
--
-- `:IskraAnnotate 12` opens pane 12's replies in a new tab page of a Neovim you already run.
--
-- Keys in a reply:
--   <CR>          note on the selection (v / V) or the current line; on a noted line, edit it
--   x             drop the note under the cursor
--   ]n / [n       next / previous note
--   p             preview what will be sent
--   <S-CR>        paste the notes into the agent's prompt, without submitting
--   <C-CR>        paste and submit
--   <Esc>         pick another reply (notes are kept)
--   q             quit (asks while notes are unsent)
-- In the note editor, <CR> saves and <S-CR> adds a line. `y`, `n`, `?` and `~` alone stand for
-- "yes", "no", "explain this to me" and "not sure". Esc then q cancels; saving an empty note
-- cancels a new note or drops an existing one.
-- `:IskraAnnotateInsert` and `:IskraAnnotateSend` do what <S-CR> and <C-CR> do, for terminals
-- that can't tell those keys from <CR>.

local M = {
  -- The `iskra` binary.
  iskra = "iskra",
  -- Open the newest reply at once; <Esc> picks another.
  auto_open_latest = true,
}

local ns = vim.api.nvim_create_namespace("iskra_annotate")

local VERDICTS = {
  y = "yes",
  n = "no",
  ["?"] = "explain this to me",
  ["~"] = "not sure",
}

-- One annotation session: the source pane, its replies, the notes taken on them.
local S = nil

local function define_highlights()
  vim.api.nvim_set_hl(0, "IskraAnnotateQuote", { link = "DiffChange", default = true })
  vim.api.nvim_set_hl(0, "IskraAnnotateNote", { link = "DiagnosticInfo", default = true })
  vim.api.nvim_set_hl(0, "IskraAnnotateSign", { link = "DiagnosticInfo", default = true })
end

local function err(msg)
  vim.notify(msg, vim.log.levels.ERROR, { title = "iskra annotate" })
end

local function info(msg)
  vim.notify(msg, vim.log.levels.INFO, { title = "iskra annotate" })
end

local function iskra(args)
  local cmd = { M.iskra }
  vim.list_extend(cmd, args)
  local ok, res = pcall(function()
    return vim.system(cmd, { text = true }):wait()
  end)
  if not ok then
    return { code = 127, stdout = "", stderr = tostring(res) }
  end
  return res
end

local function trim(s)
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function normalize_newlines(s)
  return (s:gsub("\r\n", "\n"):gsub("\r", "\n"))
end

-- Selected reply text as a quote: strip trailing spaces per line and outer blank lines, keeping
-- relative indentation across multi-line selections (matches `iskra-gui/src/notes.rs`).
local function clean_quote(s)
  local lines = vim.split(normalize_newlines(s), "\n", { plain = true })
  local first, last = nil, nil
  for i, line in ipairs(lines) do
    lines[i] = line:gsub("%s+$", "")
    if lines[i]:match("%S") then
      first = first or i
      last = i
    end
  end
  if not first then
    return ""
  end
  local out = {}
  for i = first, last do
    table.insert(out, lines[i])
  end
  return table.concat(out, "\n")
end

-- Lines of `s` for `writefile`/buffer APIs without creating an extra blank trailing line.
local function payload_lines(s)
  return vim.split((s:gsub("\n$", "")), "\n", { plain = true })
end

local function first_line(s, max)
  local line = trim(s):match("^[^\n]*") or ""
  if vim.fn.strchars(line) > max then
    line = vim.fn.strcharpart(line, 0, max) .. "…"
  end
  return line
end

local function notes_on(n)
  return vim.tbl_filter(function(note)
    return note.turn == n
  end, S.notes)
end

local function plural(count, word)
  return count .. " " .. word .. (count == 1 and "" or "s")
end

-- Every note in reading order: older replies first, then down each reply.
local function ordered_notes()
  local list = vim.list_slice(S.notes)
  table.sort(list, function(a, b)
    if a.turn ~= b.turn then
      return a.turn > b.turn
    end
    if a.l1 ~= b.l1 then
      return a.l1 < b.l1
    end
    return a.id < b.id
  end)
  return list
end

--- The text pasted into the agent: copy mode's format (`iskra-gui/src/notes.rs`).
function M.format(notes)
  local out = { "Notes on your reply:" }
  for i, note in ipairs(notes) do
    table.insert(out, "")
    local num = i .. ". "
    local indent = string.rep(" ", #num)
    for j, line in ipairs(vim.split(note.quote, "\n", { plain = true })) do
      table.insert(out, (j == 1 and num or indent) .. "> " .. line)
    end
    for _, line in ipairs(vim.split(note.note, "\n", { plain = true })) do
      table.insert(out, indent .. line)
    end
  end
  return table.concat(out, "\n") .. "\n"
end

local function render(n)
  local buf = S.bufs[n]
  if not buf or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  vim.api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  local last = vim.api.nvim_buf_line_count(buf)
  for _, note in ipairs(notes_on(n)) do
    local l2 = math.min(note.l2, last)
    for row = note.l1, l2 do
      vim.api.nvim_buf_set_extmark(buf, ns, row - 1, 0, {
        line_hl_group = "IskraAnnotateQuote",
        sign_text = "▍",
        sign_hl_group = "IskraAnnotateSign",
        priority = 50,
      })
    end
    local virt = {}
    for _, line in ipairs(vim.split(note.note, "\n", { plain = true })) do
      table.insert(virt, { { "  ▎ " .. line, "IskraAnnotateNote" } })
    end
    vim.api.nvim_buf_set_extmark(buf, ns, l2 - 1, 0, { virt_lines = virt })
  end
end

local function winbar(n)
  local count = #S.notes
  local total = count > 0 and ("  " .. plural(count, "note")) or ""
  return string.format(
    " %%%%%d · reply %d/%d%s%%=<CR> note · x drop · p preview · S-CR insert · C-CR send · Esc replies · q quit ",
    S.pane,
    n,
    #S.turns,
    total
  )
end

local function refresh(n)
  render(n)
  for _, win in ipairs(vim.api.nvim_list_wins()) do
    local wbuf = vim.api.nvim_win_get_buf(win)
    for tn, b in pairs(S.bufs) do
      if b == wbuf then
        vim.wo[win].winbar = winbar(tn)
      end
    end
  end
end

-- The note editor: a small float under the cursor. `on_save(text)` gets the note, expanded.
local function edit_note(quote, initial, on_save)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = "wipe"
  vim.bo[buf].filetype = "markdown"
  if initial then
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, vim.split(initial, "\n", { plain = true }))
  end
  local max_w = math.max(1, vim.o.columns - 2)
  local width = math.min(max_w, math.max(40, math.min(90, math.floor(vim.o.columns * 0.7))))
  local title_max = math.max(1, width - 8)
  local win = vim.api.nvim_open_win(buf, true, {
    relative = "cursor",
    row = 1,
    col = 0,
    width = width,
    height = math.max(1, math.min(5, math.max(1, vim.o.lines - 4))),
    style = "minimal",
    border = "rounded",
    title = " > " .. first_line(quote, title_max) .. " ",
    title_pos = "left",
    footer = " <CR> save · <S-CR> new line · y n ? ~ · Esc q cancel ",
    footer_pos = "right",
  })
  vim.wo[win].wrap = true
  local done = false
  local function close()
    done = true
    vim.cmd.stopinsert()
    if vim.api.nvim_win_is_valid(win) then
      vim.api.nvim_win_close(win, true)
    end
  end
  local function save()
    local text = trim(table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), "\n"))
    close()
    on_save(VERDICTS[text] or text)
  end
  local o = { buffer = buf, nowait = true }
  vim.keymap.set({ "i", "n" }, "<CR>", save, o)
  vim.keymap.set("i", "<S-CR>", "<CR>", { buffer = buf, noremap = true })
  vim.keymap.set("n", "q", close, o)
  vim.api.nvim_create_autocmd("WinLeave", {
    buffer = buf,
    once = true,
    callback = function()
      if not done then
        vim.schedule(close)
      end
    end,
  })
  if initial then
    local last_line = vim.api.nvim_buf_line_count(buf)
    vim.api.nvim_win_set_cursor(win, { last_line, 0 })
    vim.cmd.startinsert({ bang = true })
  else
    vim.cmd.startinsert()
  end
end

local function add_note(n, l1, l2, quote)
  if not S then
    return
  end
  quote = clean_quote(quote)
  if quote == "" then
    info("nothing to quote on an empty line")
    return
  end
  edit_note(quote, nil, function(text)
    if not S or text == "" then
      return
    end
    S.next_id = S.next_id + 1
    table.insert(S.notes, { id = S.next_id, turn = n, l1 = l1, l2 = l2, quote = quote, note = text })
    refresh(n)
  end)
end

local function note_under_cursor(n)
  local row = vim.api.nvim_win_get_cursor(0)[1]
  local found = nil
  for _, note in ipairs(notes_on(n)) do
    if note.l1 <= row and row <= note.l2 and (not found or note.id > found.id) then
      found = note
    end
  end
  return found
end

local function note_here(n)
  if not S then
    return
  end
  local existing = note_under_cursor(n)
  if existing then
    edit_note(existing.quote, existing.note, function(text)
      if not S then
        return
      end
      if text == "" then
        S.notes = vim.tbl_filter(function(x)
          return x ~= existing
        end, S.notes)
      else
        existing.note = text
      end
      refresh(n)
    end)
    return
  end
  local row = vim.api.nvim_win_get_cursor(0)[1]
  local line = vim.api.nvim_buf_get_lines(0, row - 1, row, false)[1] or ""
  add_note(n, row, row, line)
end

local function note_selection(n)
  if not S then
    return
  end
  local mode = vim.fn.mode()
  local from, to = vim.fn.getpos("v"), vim.fn.getpos(".")
  local lines = vim.fn.getregion(from, to, { type = mode })
  local l1, l2 = math.min(from[2], to[2]), math.max(from[2], to[2])
  -- Leave Visual mode now, before any key still queued behind this one.
  vim.cmd.normal({ args = { vim.keycode("<Esc>") }, bang = true })
  add_note(n, l1, l2, table.concat(lines, "\n"))
end

local function drop_note(n)
  if not S then
    return
  end
  local note = note_under_cursor(n)
  if not note then
    info("no note on this line")
    return
  end
  S.notes = vim.tbl_filter(function(x)
    return x ~= note
  end, S.notes)
  refresh(n)
end

local function jump_note(n, dir)
  if not S then
    return
  end
  local row = vim.api.nvim_win_get_cursor(0)[1]
  local rows = {}
  for _, note in ipairs(notes_on(n)) do
    table.insert(rows, note.l1)
  end
  table.sort(rows)
  if #rows == 0 then
    return
  end
  local target = nil
  if dir > 0 then
    for _, r in ipairs(rows) do
      if r > row then
        target = r
        break
      end
    end
    target = target or rows[1]
  else
    for i = #rows, 1, -1 do
      if rows[i] < row then
        target = rows[i]
        break
      end
    end
    target = target or rows[#rows]
  end
  vim.api.nvim_win_set_cursor(0, { target, 0 })
end

local function clear_session_if_closed()
  if not S then
    return
  end
  if not S.quit and not vim.api.nvim_tabpage_is_valid(S.tab) then
    local bufs = S.bufs
    S = nil
    for _, buf in pairs(bufs) do
      if vim.api.nvim_buf_is_valid(buf) then
        pcall(vim.api.nvim_buf_delete, buf, { force = true })
      end
    end
    return
  end
  if next(S.bufs) == nil then
    return
  end
  for _, buf in pairs(S.bufs) do
    if vim.api.nvim_buf_is_valid(buf) then
      return
    end
  end
  S = nil
end

local function finish()
  local session = S
  if not session then
    return
  end
  S = nil
  if session.augroup then
    pcall(vim.api.nvim_del_augroup_by_id, session.augroup)
  end
  if session.quit then
    vim.cmd("qall!")
    return
  end
  if vim.api.nvim_tabpage_is_valid(session.tab) and #vim.api.nvim_list_tabpages() > 1 then
    pcall(vim.cmd.tabclose, { args = { vim.api.nvim_tabpage_get_number(session.tab) } })
  end
  for _, buf in pairs(session.bufs) do
    if vim.api.nvim_buf_is_valid(buf) then
      pcall(vim.api.nvim_buf_delete, buf, { force = true })
    end
  end
end

--- Paste the notes into the agent's prompt; with `submit`, press Enter after them. The notes
--- stay when iskra refuses (the agent waits on a permission prompt) or the send fails.
function M.deliver(submit)
  if not S then
    return
  end
  if #S.notes == 0 then
    info("no notes yet: <CR> on a line or a selection adds one")
    return
  end
  local file = vim.fn.tempname()
  local ok, write_rc = pcall(vim.fn.writefile, payload_lines(M.format(ordered_notes())), file)
  if not ok or write_rc ~= 0 then
    pcall(vim.fn.delete, file)
    err("couldn't write temporary notes file")
    return
  end
  local args = { "send", tostring(S.pane), "-f", file, "--bracketed" }
  if submit then
    table.insert(args, "--enter")
    -- The agent may have quit since: its shell would run the notes.
    table.insert(args, "--require-agent")
  end
  local res = iskra(args)
  vim.fn.delete(file)
  if res.code ~= 0 then
    err(trim(res.stderr ~= "" and res.stderr or ("iskra send exited " .. res.code)))
    return
  end
  info(plural(#S.notes, "note") .. (submit and " sent to %" or " pasted into %") .. S.pane)
  finish()
end

local function preview()
  if not S then
    return
  end
  if #S.notes == 0 then
    info("no notes yet")
    return
  end
  local lines = payload_lines(M.format(ordered_notes()))
  local buf = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].bufhidden = "wipe"
  vim.bo[buf].modifiable = false
  vim.bo[buf].filetype = "markdown"
  local width = math.max(1, math.min(100, math.floor(vim.o.columns * 0.8), vim.o.columns - 2))
  local height = math.max(1, math.min(#lines, math.max(1, math.floor(vim.o.lines * 0.7))))
  local win = vim.api.nvim_open_win(buf, true, {
    relative = "editor",
    row = math.max(0, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(0, math.floor((vim.o.columns - width) / 2)),
    width = width,
    height = height,
    border = "rounded",
    title = " what %" .. S.pane .. " will get ",
    footer = " S-CR insert · C-CR send · q back ",
    footer_pos = "right",
  })
  vim.wo[win].wrap = true
  local o = { buffer = buf, nowait = true }
  local function back()
    if vim.api.nvim_win_is_valid(win) then
      vim.api.nvim_win_close(win, true)
    end
  end
  vim.keymap.set("n", "q", back, o)
  vim.keymap.set("n", "<Esc>", back, o)
  vim.keymap.set("n", "<S-CR>", function()
    back()
    M.deliver(false)
  end, o)
  vim.keymap.set("n", "<C-CR>", function()
    back()
    M.deliver(true)
  end, o)
end

local function quit()
  if not S then
    return
  end
  if #S.notes > 0 then
    local choice = vim.fn.confirm(
      plural(#S.notes, "note") .. " not sent to %" .. S.pane .. ".",
      "&Drop them\n&Keep editing",
      2
    )
    if choice ~= 1 then
      return
    end
  end
  finish()
end

local show_reply

--- Pick a reply to annotate.
function M.pick()
  if not S then
    return
  end
  vim.ui.select(S.turns, {
    prompt = "Agent replies on %" .. S.pane,
    format_item = function(t)
      local count = #notes_on(t.n)
      local prompt = t.prompt and first_line(t.prompt, 50) or ""
      return string.format(
        "%d. %s%s%s — %s",
        t.n,
        prompt ~= "" and ("“" .. prompt .. "”") or "(no prompt)",
        count > 0 and string.format(" [%s]", plural(count, "note")) or "",
        t.app and (" · " .. t.app) or "",
        first_line(t.first_line or "", 60)
      )
    end,
  }, function(t)
    if not S then
      return
    end
    if t then
      show_reply(t.n)
    elseif next(S.bufs) == nil then
      finish()
    end
  end)
end

show_reply = function(n)
  if not S then
    return
  end
  local turn = S.turns[n]
  local buf = S.bufs[n]
  if not buf or not vim.api.nvim_buf_is_valid(buf) then
    buf = vim.api.nvim_create_buf(false, true)
    S.bufs[n] = buf
    vim.api.nvim_buf_set_name(buf, string.format("iskra-annotate://%d/%d", S.pane, n))
    local text = normalize_newlines(turn.text or ""):gsub("%s+$", "")
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, vim.split(text, "\n", { plain = true }))
    vim.bo[buf].buftype = "nofile"
    vim.bo[buf].bufhidden = "hide"
    vim.bo[buf].swapfile = false
    vim.bo[buf].modifiable = false
    vim.bo[buf].filetype = "markdown"
    local o = { buffer = buf, nowait = true }
    vim.keymap.set("n", "<CR>", function()
      note_here(n)
    end, o)
    vim.keymap.set("x", "<CR>", function()
      note_selection(n)
    end, o)
    vim.keymap.set("n", "x", function()
      drop_note(n)
    end, o)
    vim.keymap.set("n", "]n", function()
      jump_note(n, 1)
    end, o)
    vim.keymap.set("n", "[n", function()
      jump_note(n, -1)
    end, o)
    vim.keymap.set("n", "p", preview, o)
    vim.keymap.set("n", "<S-CR>", function()
      M.deliver(false)
    end, o)
    vim.keymap.set("n", "<C-CR>", function()
      M.deliver(true)
    end, o)
    vim.keymap.set("n", "<Esc>", M.pick, o)
    vim.keymap.set("n", "q", quit, o)
  end
  vim.api.nvim_win_set_buf(0, buf)
  vim.wo.wrap = true
  vim.wo.linebreak = true
  vim.wo.signcolumn = "yes:1"
  vim.wo.conceallevel = 2
  refresh(n)
end

local function is_fresh_empty_nvim()
  if #vim.api.nvim_list_tabpages() ~= 1 or #vim.api.nvim_tabpage_list_wins(0) ~= 1 then
    return false
  end
  local buf = vim.api.nvim_get_current_buf()
  if vim.api.nvim_buf_get_name(buf) ~= "" or vim.bo[buf].modified or vim.bo[buf].buftype ~= "" then
    return false
  end
  if vim.api.nvim_buf_line_count(buf) ~= 1 then
    return false
  end
  return (vim.api.nvim_buf_get_lines(buf, 0, 1, false)[1] or "") == ""
end

--- Start annotating the replies of `opts.pane`, or of $ISKRA_SOURCE_PANE: the pane focused when
--- iskra started this Neovim from a `[commands.*]` key. Started in a fresh empty Neovim (or with
--- `opts.quit = true`), Neovim quits when the notes are delivered or dropped, closing the popup.
function M.open(opts)
  opts = opts or {}
  define_highlights()
  clear_session_if_closed()
  local raw = opts.pane or vim.env.ISKRA_SOURCE_PANE
  local quit_when_done = opts.quit
  if quit_when_done == nil then
    quit_when_done = opts.pane == nil and is_fresh_empty_nvim()
  end
  -- Started for this alone, Neovim shows why it can't go on in a scratch buffer, and q closes it.
  local function fail(msg)
    if not quit_when_done then
      err(msg)
      return
    end
    local buf = vim.api.nvim_create_buf(false, true)
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "iskra annotate: " .. msg, "", "q closes" })
    vim.bo[buf].buftype = "nofile"
    vim.bo[buf].bufhidden = "wipe"
    vim.bo[buf].swapfile = false
    vim.bo[buf].modifiable = false
    vim.api.nvim_win_set_buf(0, buf)
    vim.keymap.set("n", "q", "<Cmd>qall!<CR>", { buffer = buf, nowait = true })
    vim.keymap.set("n", "<Esc>", "<Cmd>qall!<CR>", { buffer = buf, nowait = true })
  end
  local target = raw and trim(tostring(raw)):gsub("^%%", "") or ""
  if target == "" then
    fail("which pane? Start it from an iskra [commands.*] key, or give one: :IskraAnnotate 12")
    return
  end
  if S then
    err("already annotating %" .. S.pane)
    return
  end
  local res = iskra({ "turns", target, "--json" })
  if res.code ~= 0 then
    fail(trim(res.stderr ~= "" and res.stderr or ("iskra turns exited " .. res.code)))
    return
  end
  local ok, listing = pcall(vim.json.decode, res.stdout, { luanil = { object = true } })
  local pane = ok and type(listing) == "table" and tonumber(listing.pane) or nil
  if not pane or type(listing.turns) ~= "table" then
    fail("can't read `iskra turns` output")
    return
  end
  if #listing.turns == 0 then
    fail(
      "%"
        .. pane
        .. " keeps no agent replies: its agent must report turns (iskra's Claude Code plugin, or OSC 7502)"
    )
    return
  end
  if not quit_when_done then
    vim.cmd.tabnew()
  end
  local augroup = vim.api.nvim_create_augroup("IskraAnnotateSession", { clear = true })
  vim.api.nvim_create_autocmd({ "TabClosed", "BufWipeout" }, {
    group = augroup,
    callback = function()
      vim.schedule(clear_session_if_closed)
    end,
  })
  S = {
    pane = pane,
    turns = listing.turns,
    notes = {},
    bufs = {},
    next_id = 0,
    quit = quit_when_done,
    tab = vim.api.nvim_get_current_tabpage(),
    augroup = augroup,
  }
  if M.auto_open_latest then
    show_reply(1)
  else
    M.pick()
  end
end

function M.setup(opts)
  opts = opts or {}
  for k, v in pairs(opts) do
    M[k] = v
  end
  define_highlights()
  vim.api.nvim_create_user_command("IskraAnnotate", function(cmd)
    M.open({ pane = cmd.args ~= "" and cmd.args or nil })
  end, { nargs = "?", desc = "Annotate an agent's replies and send the notes back (iskra)" })
  vim.api.nvim_create_user_command("IskraAnnotateInsert", function()
    M.deliver(false)
  end, { desc = "Paste the notes into the agent's prompt without submitting" })
  vim.api.nvim_create_user_command("IskraAnnotateSend", function()
    M.deliver(true)
  end, { desc = "Paste the notes into the agent's prompt and submit" })
  return M
end

return M
