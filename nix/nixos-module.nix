# NixOS module: `imports = [ inputs.iskra.nixosModules.default ]; programs.iskra.enable = true;`
#
# Installs iskra (GUI, server, CLI and the desktop entry), turns on the graphics stack wgpu needs,
# and sources the zsh integration. With `claudeCode.enable` it also installs a `claude` wrapper
# that loads the iskra plugin straight from the store, and with `pi.enable` a `pi` wrapper that
# loads the iskra extension. Nothing is written outside the store; the
# Neovim shims are referenced from Nix as `${config.programs.iskra.package}/share/iskra/nvim`.
# Per-user settings stay in ~/.config/iskra/config.toml.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.iskra;
  share = "${cfg.package}/share";

  # `claude --plugin-dir <store path>` on every run: the plugin always matches the installed
  # iskra, and nothing is registered in ~/.claude that a later rebuild would leave stale.
  claudeWrapper = pkgs.symlinkJoin {
    name = "claude-code-iskra";
    paths = [ cfg.claudeCode.package ];
    nativeBuildInputs = [ pkgs.makeWrapper ];
    postBuild = ''
      wrapProgram "$out/bin/claude" \
        --add-flag "--plugin-dir" \
        --add-flag "${share}/iskra/claude-plugin"${lib.optionalString cfg.claudeCode.tui.enable '' \
        --add-flag "--plugin-dir" \
        --add-flag "${cfg.claudeCode.tui.package}/share/iskra/tui-plugin"''}
    '';
    meta.mainProgram = "claude";
  };

  # `pi --extension <store path>`, for the same reason. Pi knows a subcommand only as its first
  # argument, so those run as they are: they load no extensions.
  piWrapper = pkgs.symlinkJoin {
    name = "pi-iskra";
    paths = [ cfg.pi.package ];
    postBuild = ''
      rm "$out/bin/pi"
      cat > "$out/bin/pi" <<'EOF'
      #!${pkgs.runtimeShell}
      case "''${1-}" in
        install | remove | uninstall | update | list | config | mcp | auth)
          exec ${cfg.pi.package}/bin/pi "$@" ;;
      esac
      exec ${cfg.pi.package}/bin/pi --extension ${share}/iskra/pi-extension ${lib.optionalString cfg.pi.tui.enable "--skill ${cfg.pi.tui.package}/share/iskra/tui-plugin/skills/tui "}"$@"
      EOF
      chmod +x "$out/bin/pi"
    '';
    meta.mainProgram = "pi";
  };

  tuiPackage =
    if cfg.package == self.packages.${pkgs.stdenv.hostPlatform.system}.iskra then
      self.packages.${pkgs.stdenv.hostPlatform.system}.tui
    else
      pkgs.callPackage ./tui.nix { iskra = cfg.package; };
in
{
  options.programs.iskra = {
    enable = lib.mkEnableOption "iskra, a Wayland GPU terminal with a built-in multiplexer";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.iskra;
      defaultText = lib.literalExpression "inputs.iskra.packages.\${pkgs.stdenv.hostPlatform.system}.iskra";
      description = "The iskra package (iskra-gui, iskra-server and the iskra CLI).";
    };

    enableZshIntegration = lib.mkOption {
      type = lib.types.bool;
      default = config.programs.zsh.enable;
      defaultText = lib.literalExpression "config.programs.zsh.enable";
      description = ''
        Source the zsh integration (OSC 133 prompt marks and OSC 7 cwd) in interactive shells.
        It powers prompt jumps, `iskra capture --last-output`, command-finished events and tab
        names. iskra already loads it into the zsh of its own panes; this covers every other one:
        a login over ssh, `exec zsh`, and other terminals that speak OSC 133 / OSC 7.
      '';
    };

    defaultTerminal = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Set `$TERMINAL` to iskra-gui for programs that launch a terminal.";
    };

    claudeCode = {
      enable = lib.mkEnableOption ''
        a system-wide `claude` that loads the iskra Claude Code plugin (agent status in the
        sidebar, session tracking, `/iskra:merge`) from the store via `--plugin-dir`. It takes
        precedence over another `claude` in the system profile, but a `claude` in your user
        profile (e.g. Home Manager) comes first on PATH and shadows it
      '';

      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.claude-code;
        defaultText = lib.literalExpression "pkgs.claude-code";
        description = "The Claude Code package to wrap (unfree in nixpkgs).";
      };

      tui = {
        enable = lib.mkEnableOption ''
          the `iskra-tui` plugin as well: Claude opens TUIs and live dashboards it writes as
          json-render specs in a pane beside its own, and reads and presses them through
          `iskra pane`. It brings Node.js 24 into the wrapper's closure
        '';

        package = lib.mkOption {
          type = lib.types.package;
          default = tuiPackage;
          defaultText = lib.literalExpression "inputs.iskra.packages.\${pkgs.stdenv.hostPlatform.system}.tui";
          description = "The `iskra-tui` package whose plugin the `claude` wrapper loads.";
        };
      };
    };

    pi = {
      enable = lib.mkEnableOption ''
        a system-wide `pi` that loads the iskra extension (conversations to fork, resume and hand
        off, clean replies, `/iskra:merge`) from the store via `--extension`. It takes precedence
        over another `pi` in the system profile, but a `pi` in your user profile (e.g. Home
        Manager) comes first on PATH and shadows it
      '';

      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.pi-coding-agent;
        defaultText = lib.literalExpression "pkgs.pi-coding-agent";
        description = "The Pi package to wrap; 1.1 or later, which reports its status itself.";
      };

      tui = {
        enable = lib.mkEnableOption ''
          the skill of `iskra-tui` as well: Pi opens TUIs and live dashboards it writes as
          json-render specs in a pane beside its own. It brings Node.js 24 into the wrapper's
          closure
        '';

        package = lib.mkOption {
          type = lib.types.package;
          default = tuiPackage;
          defaultText = lib.literalExpression "inputs.iskra.packages.\${pkgs.stdenv.hostPlatform.system}.tui";
          description = "The `iskra-tui` package whose skill the `pi` wrapper loads.";
        };
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !cfg.claudeCode.tui.enable || cfg.claudeCode.enable;
        message = "programs.iskra.claudeCode.tui.enable requires programs.iskra.claudeCode.enable = true";
      }
      {
        assertion = !cfg.pi.tui.enable || cfg.pi.enable;
        message = "programs.iskra.pi.tui.enable requires programs.iskra.pi.enable = true";
      }
    ];
    environment.systemPackages = [
      cfg.package
    ]
    ++ lib.optional cfg.claudeCode.enable (lib.hiPrio claudeWrapper)
    ++ lib.optional cfg.pi.enable (lib.hiPrio piWrapper);

    # wgpu renders through Vulkan or GL.
    hardware.graphics.enable = lib.mkDefault true;

    programs.zsh.interactiveShellInit = lib.mkIf cfg.enableZshIntegration ''
      source ${share}/zsh/plugins/iskra/iskra.plugin.zsh
    '';

    environment.sessionVariables.TERMINAL = lib.mkIf cfg.defaultTerminal (
      cfg.package.meta.mainProgram or "iskra-gui"
    );
  };
}
