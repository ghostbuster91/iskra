# Installing

All native dependencies (`libghostty-vt`, Wayland, xkbcommon, Vulkan, fontconfig/freetype/harfbuzz) come from the Nix flake.

## Nix

Try it without installing anything:

```sh
nix run github:ghostbuster91/iskra                        # the GUI
nix run github:ghostbuster91/iskra#cli -- config init     # the `iskra` CLI
```

Nix asks whether to use the [binary cache](#binary-cache); say yes and it downloads iskra instead of compiling it. Append `/v0.3.0` (or another tag) to the flake reference to pin a release. From a checkout, the same commands are `nix run .` and `nix run .#cli -- config init`.

Or add the flake to your system and install `packages.<system>.iskra`, which ships `iskra-gui`, `iskra-server`, the `iskra` CLI, a desktop entry, and the integrations under `$out/share/`. (`packages.<system>.cli` exposes just the `iskra` CLI from the same build, and `packages.<system>.claude-plugin` the Claude Code plugin directory.)

## Binary cache

CI builds `main` and release tags for x86_64-linux and aarch64-linux and pushes them to the `iskra` Cachix cache. Add it, and Nix downloads iskra instead of compiling it and running its tests:

```nix
# NixOS
nix.settings = {
  substituters = [ "https://iskra.cachix.org" ];
  trusted-public-keys = [ "iskra.cachix.org-1:o4ChzxpPp/If0vwEeQ2CfDnEU9Wn6VLSZDupGpfygiw=" ];
};
```

```sh
# Other systems: /etc/nix/nix.conf (or `cachix use iskra`)
extra-substituters = https://iskra.cachix.org
extra-trusted-public-keys = iskra.cachix.org-1:o4ChzxpPp/If0vwEeQ2CfDnEU9Wn6VLSZDupGpfygiw=
```

Running the flake itself (`nix run`, `nix build`) offers the cache for that one command; accept it when asked, or pass `--accept-flake-config`. Nix only uses it if your user is in `trusted-users`.

The cache only holds iskra built with the nixpkgs pinned in its own `flake.lock`, so don't make the flake's `nixpkgs` input follow yours (see [NixOS](#nixos)).

## NixOS

The flake's NixOS module installs iskra and wires up the integrations:

```nix
# flake.nix
inputs.iskra.url = "github:ghostbuster91/iskra";

# configuration.nix (with `inputs` in specialArgs)
imports = [ inputs.iskra.nixosModules.default ];
programs.iskra = {
  enable = true;
  # enableZshIntegration = true;  # default: programs.zsh.enable
  # defaultTerminal = true;       # sets $TERMINAL to iskra-gui
  # claudeCode.enable = true;     # `claude` loads the iskra plugin from the store
  # pi.enable = true;             # `pi` loads the iskra extension from the store
};
```

It installs the package (with its desktop entry), enables `hardware.graphics`, and sources the zsh integration.

iskra is built with the nixpkgs in its own `flake.lock`, the build the [binary cache](#binary-cache) holds. The price is a second nixpkgs, with iskra's own glibc and libraries. `inputs.iskra.inputs.nixpkgs.follows = "nixpkgs"` builds it with yours instead (nixos-unstable only, as iskra needs `libghostty-vt`), compiled and tested on your machine because the cache has no build to match. Switch to that if `iskra-gui` can't load your GPU drivers: they come from your nixpkgs, and once it moves to a newer glibc than iskra's lock has, the drivers need symbols iskra's glibc lacks.

The module writes nothing outside the store: point Nix-managed configs at the package instead, e.g. with Home Manager:

```nix
programs.neovim.extraLuaConfig = let nvim = "${osConfig.programs.iskra.package}/share/iskra/nvim"; in ''
  dofile("${nvim}/smart-splits-iskra.lua").setup()
  dofile("${nvim}/iskra-follow.lua").setup({ keymap = "<leader>if" })
  dofile("${nvim}/claudecode-iskra.lua").setup({ agent = "claude" })
  dofile("${nvim}/iskra-annotate.lua").setup()
'';
```

`claudeCode.enable` installs a `claude` that runs `claude --plugin-dir <store path> "$@"`, so the plugin always matches the installed iskra and nothing is registered in `~/.claude`. It wraps `claudeCode.package` (default `pkgs.claude-code`, which is unfree, so it needs `nixpkgs.config.allowUnfree`) and wins over another `claude` in `environment.systemPackages`. A `claude` in your user profile (Home Manager, `nix profile`, npm) comes earlier on `PATH`, so wrap that one instead, with `${osConfig.programs.iskra.package}/share/iskra/claude-plugin` (or `inputs.iskra.packages.<system>.claude-plugin` in standalone Home Manager).

`pi.enable` does the same for [Pi](#pi-extension): a `pi` that runs `pi --extension <store path> "$@"`, around `pi.package` (default `pkgs.pi-coding-agent`). Pi's subcommands, such as `pi install`, run without the flag, because Pi knows them only as the first argument.

Your settings stay in `~/.config/iskra/config.toml`. Fonts come from fontconfig, so add the font you set as `[font] family` to `fonts.packages`.

## Build from source

```sh
nix develop          # or: direnv allow
cargo build --release --workspace
```

The binaries land in `target/release/`. Run them from the dev shell, which provides the `LD_LIBRARY_PATH` the GUI needs. Nix is the primary supported build environment; building without Nix requires Rust (edition 2024), `pkg-config`, `libghostty-vt` 1.1 or a later 1.x (the build refuses any other), and development libraries for SQLite, zstd, Wayland, `xkbcommon`, Vulkan, Fontconfig, FreeType, and HarfBuzz.

## Arch Linux

`packaging/arch/PKGBUILD` builds a package of the release it is tagged with against the `libghostty-vt` of Arch's `extra` repository. It works for releases after 0.3.0, the first that build with `libghostty-vt` 1.1. In a checkout of the release's tag:

```sh
cd packaging/arch
makepkg -si
```

The package installs `iskra`, `iskra-gui` and `iskra-server`, a desktop entry, and the [integrations](#integrations) below under `/usr/share/iskra/` (the zsh plugin and completion under `/usr/share/zsh/`). It uses the system's GPU drivers.

`packaging/arch/test.sh` builds that package from a checkout in an `archlinux:base-devel` container (podman or docker), runs the tests, and installs it there.

## Integrations

The integrations are shipped in `contrib/` and installed into the `iskra` Nix package (`$out/share/zsh/plugins/iskra/`, `$out/share/iskra/claude-plugin/`, `$out/share/iskra/pi-extension/`, `$out/share/iskra/agy-plugin/`, `$out/share/iskra/nvim/`, `$out/share/iskra/shaders/`). Full details and manual hook configs live in [docs/workflows.md](workflows.md).

### Shell integration (zsh)

Emits OSC 133 prompt marks and OSC 7 cwd (for prompt jumps, `iskra capture --last-output`, and tab names). iskra loads it into the zsh of its panes without any setup (`[terminal] shell_integration`). To have it over ssh, in containers, in a `zsh` you start yourself or in other terminals too, load it yourself:

- **Home Manager:**
  ```nix
  programs.zsh.plugins = [{
    name = "iskra";
    src = "${inputs.iskra}/contrib/shell"; # or "${iskra}/share/zsh/plugins/iskra"
    file = "iskra.plugin.zsh";
  }];
  ```
- **NixOS:** the module above sources it when `programs.zsh.enable` is on, or by hand: `programs.zsh.interactiveShellInit = "source ${inputs.iskra}/contrib/shell/iskra.plugin.zsh";`
- **Non-Nix (`.zshrc`):** `source /path/to/iskra/contrib/shell/iskra.plugin.zsh`

Tab completion for the `iskra` CLI (commands, `iskra wt` options, worktree and branch names, and `iskra daemons`) comes with the Nix package. Without it, add `fpath=(/path/to/iskra/contrib/shell/site-functions $fpath)` to `.zshrc` before `compinit`.

### Claude Code plugin & hooks

Reports live agent status, turns (`OSC 7502`), session IDs (`fork` / `review` / `handoff`), and Neovim follow-mode edit events, plus `/iskra:merge`, `/iskra:supervise` (one agent watching over another until its task is done) and the `iskra` agent skill.

- **Home Manager / Nix:** use `inputs.iskra.packages.<system>.claude-plugin` (or `${iskra}/share/iskra/claude-plugin`), which pins every hook to that build's `iskra` binary (pass via `claude --plugin-dir`, symlink via `xdg.dataFile`, or reference its `hooks/*.sh` in `~/.claude/settings.json`).
- **Non-Nix (plugin):** `claude plugin marketplace add /path/to/iskra && claude plugin install iskra@iskra` (or `claude --plugin-dir /path/to/iskra/contrib/claude-plugin`).
- **Manual `~/.claude/settings.json`:** see [docs/workflows.md §4.6](workflows.md#46-claude-code-plugin--hooks).
- **Agent-made TUIs (optional, needs Node.js 24):** the separate `iskra-tui` plugin lets Claude open TUIs and live dashboards beside its pane. Use `packages.<system>.tui` (`$out/share/iskra/tui-plugin`), `programs.iskra.claudeCode.tui.enable = true` in the NixOS module, or `claude plugin install iskra-tui@iskra`; see [docs/workflows.md §3d](workflows.md#3d-agent-made-tuis-and-live-dashboards-iskra-tui).

### Pi extension

For [Pi](https://pi.dev) 1.1 or later, which reports its status by itself: turns, session IDs (`fork` / `resume` / `handoff`), Neovim follow-mode edit events, `/iskra:merge`, the `iskra` and `supervise` skills, and Pi's model and prompts through `iskra pane`. Details are in [docs/workflows.md §4.8](workflows.md#48-pi-extension).

- **NixOS:** `programs.iskra.pi.enable = true`; `programs.iskra.pi.tui.enable = true` adds the skill for agent-made TUIs, with Node.js 24.
- **Home Manager / Nix:** list `inputs.iskra.packages.<system>.pi-extension` (or `${iskra}/share/iskra/pi-extension`) under `extensions` in `~/.pi/agent/settings.json`. It calls that build's `iskra`; `ISKRA_BIN` overrides it.
- **Non-Nix:** `pi install /path/to/iskra/contrib/pi`.

### Antigravity CLI plugin

For `agy`, which reports its status by itself: the conversation (`resume`) and clean turns (`handoff`, `iskra capture --last-turn`). It also needs an adapter in `config.toml`. Details are in [docs/workflows.md §4.9](workflows.md#49-antigravity-cli-plugin).

- **Home Manager / Nix:** link `${inputs.iskra.packages.<system>.agy-plugin}/hooks.json` to `~/.gemini/config/hooks.json`.
- **Non-Nix:** `agy plugin install /path/to/iskra/contrib/agy`; needs `jq`.

### Neovim shims

Drop-in Lua shims in [`contrib/nvim/`](../contrib/nvim): `iskra-follow.lua` (`:IskraFollow` live edit following + flash), `iskra-annotate.lua` (`:IskraAnnotate` line-by-line agent reply notes), `smart-splits-iskra.lua` (`Ctrl+h/j/k/l` navigation + `Alt+h/j/k/l` resize across Neovim and iskra panes), and `claudecode-iskra.lua`. (Hint `OPEN` works with zero Neovim config.)

- **Home Manager (`programs.neovim.extraLuaConfig`):**
  ```nix
  programs.neovim.extraLuaConfig = ''
    dofile("${inputs.iskra}/contrib/nvim/iskra-follow.lua").setup({ enabled = false, keymap = "<leader>if" })
    dofile("${inputs.iskra}/contrib/nvim/iskra-annotate.lua").setup()
    dofile("${inputs.iskra}/contrib/nvim/smart-splits-iskra.lua").setup()
    dofile("${inputs.iskra}/contrib/nvim/claudecode-iskra.lua").setup({ agent = "claude" })
  '';
  ```
- **NixOS (`programs.neovim.configure.customRC`):** wrap the same `dofile(...)` calls in `lua << EOF ... EOF`, with `${config.programs.iskra.package}/share/iskra/nvim/...` as the path.
- **Non-Nix (`init.lua`):** `dofile("/path/to/iskra/contrib/nvim/iskra-follow.lua").setup({ enabled = false })` (and same for `iskra-annotate.lua` / `smart-splits-iskra.lua` / `claudecode-iskra.lua`).

### yazi plugin

[`contrib/yazi/iskra.yazi`](../contrib/yazi/iskra.yazi/main.lua) publishes yazi's directory and hovered file on its pane and lets `iskra pane call` move it. Setup, and opening files from yazi through `[open]`, are in [docs/workflows.md](workflows.md#opening-files-and-links-iskra-open-open).

### Custom shaders

A shader written for Ghostty's `custom-shader` runs over the focused pane. Copy [`contrib/shaders/lantern-cursor.glsl`](../contrib/shaders/lantern-cursor.glsl) (a gliding cursor with a trail, glow and embers) next to your config and name it:

```toml
[shader]
path = "shaders/lantern-cursor.glsl"      # relative to config.toml; `~/` works
```

`scope = "window"` runs it over the whole window, and `animation = "always"` keeps a shader that moves on its own going. [`contrib/shaders/README.md`](../contrib/shaders/README.md) has the options and what to expect from other Ghostty shaders.

