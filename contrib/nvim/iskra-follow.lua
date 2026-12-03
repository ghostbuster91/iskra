-- Drop-in Neovim follow-mode shim for `iskra` (`iskra editor reveal`).
--
-- Features:
--   * `:IskraFollow`    — toggle follow mode (`vim.g.iskra_follow`)
--   * `:IskraFollowOn`  — enable follow mode
--   * `:IskraFollowOff` — disable follow mode (loaded buffers still `:checktime` on agent edits)
--   * `IskraFollowFlash` highlight group (default links to `DiffAdd`; override in your colorscheme)
--   * `M.statusline()` helper for statuslines (e.g. lualine)
--
-- Usage (e.g. in your init.lua):
--   dofile("/path/to/iskra/contrib/nvim/iskra-follow.lua").setup({
--     enabled = false,     -- start off; toggle with :IskraFollow
--     flash_ms = 1500,     -- transient line-flash duration in ms (0 disables auto-clear)
--     keymap = nil,        -- e.g. "<leader>if" to toggle follow mode
--     notify = true,       -- show a notification when toggling
--   })

local M = {
  notify = true,
}

local function define_highlight(opts)
  local hl = opts and opts.highlight or { link = "DiffAdd", default = true }
  vim.api.nvim_set_hl(0, "IskraFollowFlash", hl)
end

function M.is_enabled()
  local v = vim.g.iskra_follow
  return v == true
    or (type(v) == "number" and v ~= 0)
    or (type(v) == "string" and v ~= "" and v ~= "0" and v ~= "false" and v ~= "off")
end

local function set_enabled(on, silent)
  vim.g.iskra_follow = on and true or false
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

function M.setup(opts)
  opts = opts or {}
  if opts.notify ~= nil then
    M.notify = opts.notify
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
end

return M
