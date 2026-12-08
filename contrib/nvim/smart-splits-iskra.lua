-- Drop-in `smart-splits.nvim` + Neovim directional navigation/resize shim for `iskra`.
--
-- Features:
--   * Seamless `Ctrl+h/j/k/l` navigation between Neovim splits and `iskra` panes
--   * Seamless `Alt+h/j/k/l` resizing of Neovim splits or `iskra` pane boundaries
--   * Or, with `setup({ keys = "arrows" })`, iskra's own keys: `Alt+Arrows` move, `Ctrl+Arrows`
--     resize. Pair it with `[keys] passthrough = ["nvim"]` in iskra's config so those keys reach
--     Neovim instead of iskra (ADR-0020).
--   * Falls back cleanly to standard Neovim window commands when not running inside `iskra`
--
-- Usage (e.g. in your lazy.nvim or init.lua):
--   dofile("/path/to/iskra/contrib/nvim/smart-splits-iskra.lua").setup()

local M = {}

local WINC_DIR = {
  left = "h",
  down = "j",
  up = "k",
  right = "l",
}

local function in_iskra()
  return vim.env.ISKRA_PANE ~= nil and vim.env.ISKRA_PANE ~= ""
end

local function iskra_cmd(args)
  local cmd = { "iskra" }
  vim.list_extend(cmd, args)
  local out = vim.fn.system(cmd)
  return vim.v.shell_error == 0, out
end

--- Move focus in `dir` ("left" | "down" | "up" | "right"):
--- tries Neovim split first; at an outer Neovim edge, hands off to `iskra focus <dir>`.
function M.move(dir)
  local cur = vim.api.nvim_get_current_win()
  vim.cmd("wincmd " .. WINC_DIR[dir])
  if vim.api.nvim_get_current_win() == cur and in_iskra() then
    iskra_cmd({ "focus", dir })
  end
end

--- Resize current split or outer `iskra` pane boundary along `dir`.
function M.resize(dir, amount)
  amount = amount or 3
  local cur = vim.api.nvim_get_current_win()
  local has_neighbor = function(d)
    local win = vim.fn.winnr(WINC_DIR[d])
    return win ~= 0 and win ~= vim.fn.winnr()
  end

  if dir == "left" or dir == "right" then
    if has_neighbor("left") or has_neighbor("right") then
      local sign = (dir == "right") and "+" or "-"
      vim.cmd("vertical resize " .. sign .. amount)
      return
    end
  else
    if has_neighbor("up") or has_neighbor("down") then
      local sign = (dir == "down") and "+" or "-"
      vim.cmd("resize " .. sign .. amount)
      return
    end
  end

  if in_iskra() and cur == vim.api.nvim_get_current_win() then
    iskra_cmd({ "resize", dir, "0.05" })
  end
end

--- Swap current pane with its `iskra` neighbor in `dir`.
function M.swap(dir)
  if in_iskra() then
    iskra_cmd({ "swap", dir })
  end
end

function M.setup(opts)
  opts = opts or {}
  local map = vim.keymap.set

  if opts.keymaps ~= false and opts.keys == "arrows" then
    map({ "n", "x", "t" }, "<A-Left>", function() M.move("left") end, { desc = "Move left (nvim / iskra)" })
    map({ "n", "x", "t" }, "<A-Down>", function() M.move("down") end, { desc = "Move down (nvim / iskra)" })
    map({ "n", "x", "t" }, "<A-Up>", function() M.move("up") end, { desc = "Move up (nvim / iskra)" })
    map({ "n", "x", "t" }, "<A-Right>", function() M.move("right") end, { desc = "Move right (nvim / iskra)" })

    map("n", "<C-Left>", function() M.resize("left") end, { desc = "Resize left (nvim / iskra)" })
    map("n", "<C-Down>", function() M.resize("down") end, { desc = "Resize down (nvim / iskra)" })
    map("n", "<C-Up>", function() M.resize("up") end, { desc = "Resize up (nvim / iskra)" })
    map("n", "<C-Right>", function() M.resize("right") end, { desc = "Resize right (nvim / iskra)" })
  elseif opts.keymaps ~= false then
    map({ "n", "t" }, "<C-h>", function() M.move("left") end, { desc = "Move left (nvim / iskra)" })
    map({ "n", "t" }, "<C-j>", function() M.move("down") end, { desc = "Move down (nvim / iskra)" })
    map({ "n", "t" }, "<C-k>", function() M.move("up") end, { desc = "Move up (nvim / iskra)" })
    map({ "n", "t" }, "<C-l>", function() M.move("right") end, { desc = "Move right (nvim / iskra)" })

    map("n", "<A-h>", function() M.resize("left") end, { desc = "Resize left (nvim / iskra)" })
    map("n", "<A-j>", function() M.resize("down") end, { desc = "Resize down (nvim / iskra)" })
    map("n", "<A-k>", function() M.resize("up") end, { desc = "Resize up (nvim / iskra)" })
    map("n", "<A-l>", function() M.resize("right") end, { desc = "Resize right (nvim / iskra)" })
  end

  -- Optional integration hook if `smart-splits.nvim` is installed: register `at_edge` callback.
  local ok, ss = pcall(require, "smart-splits")
  if ok and opts.integrate_smart_splits ~= false then
    ss.setup(vim.tbl_deep_extend("force", opts.smart_splits or {}, {
      at_edge = function(ctx)
        if in_iskra() then
          iskra_cmd({ "focus", ctx.direction })
        end
      end,
    }))
  end
end

return M
