{
  description = "iskra — native GPU terminal emulator and persistent multiplexer (Linux/Wayland, macOS)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  # CI pushes `main` and release tags here (.github/workflows/ci.yml). Nix asks before using it,
  # and only for commands run on this flake, not for systems that take it as an input.
  nixConfig = {
    extra-substituters = [ "https://iskra.cachix.org" ];
    extra-trusted-public-keys = [
      "iskra.cachix.org-1:o4ChzxpPp/If0vwEeQ2CfDnEU9Wn6VLSZDupGpfygiw="
    ];
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        # The AppKit shell (ADR-0040).
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      mkNativeLibs =
        pkgs:
        let
          inherit (pkgs) lib;
          inherit (pkgs.stdenv.hostPlatform) isLinux;
        in
        {
          # Link-time C libraries for VT emulation, and on Linux for Wayland input, GPU rendering
          # and text shaping. macOS has its own of those: AppKit, Metal and the system fonts come
          # with the SDK the stdenv provides.
          # If you need a newer libghostty-vt than nixpkgs carries, add
          # `inputs.ghostty.url = "github:ghostty-org/ghostty"` and swap in
          # `inputs.ghostty.packages.${system}.libghostty-vt`.
          buildInputs = [
            pkgs.libghostty-vt
            # Compresses Kitty image chunks for remote GUIs (ADR-0028); `zstd-sys` finds it
            # through pkg-config.
            pkgs.zstd
            # The history of shell commands (ADR-0038); `libsqlite3-sys` finds it the same way.
            pkgs.sqlite
          ]
          ++ lib.optionals isLinux (
            with pkgs;
            [
              wayland
              libxkbcommon
              vulkan-loader
              libGL # libglvnd: provides both libGL and libEGL
              fontconfig
              freetype
              harfbuzz
            ]
          );

          # Libraries loaded via dlopen at runtime by Wayland / wgpu / EGL stacks.
          runtimeLibs = lib.optionals isLinux (
            with pkgs;
            [
              wayland
              libxkbcommon
              vulkan-loader
              libGL
            ]
          );
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib;
          inherit (pkgs.stdenv.hostPlatform) isLinux;
          libs = mkNativeLibs pkgs;
        in
        {
          default = self.packages.${pkgs.stdenv.hostPlatform.system}.iskra;

          iskra = pkgs.rustPlatform.buildRustPackage {
            pname = "iskra";
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
            src = ./.;

            cargoLock.lockFile = ./Cargo.lock;

            # For `--version`: the source here has no `.git` to read the commit from.
            env.ISKRA_COMMIT = self.shortRev or self.dirtyShortRev or "";

            # Every crate's tests run, and every failure is in one log, not only the first
            # crate's.
            cargoTestFlags = [ "--no-fail-fast" ];

            nativeBuildInputs = [
              pkgs.pkg-config
            ]
            ++ lib.optionals isLinux [
              pkgs.patchelf
              pkgs.copyDesktopItems
            ];

            # The window's app_id is "iskra"; StartupWMClass ties it to this entry.
            desktopItems = lib.optionals isLinux [
              (pkgs.makeDesktopItem {
                name = "iskra";
                desktopName = "iskra";
                genericName = "Terminal";
                comment = "GPU terminal with a built-in persistent multiplexer";
                exec = "iskra-gui";
                icon = "utilities-terminal";
                terminal = false;
                categories = [
                  "System"
                  "TerminalEmulator"
                ];
                keywords = [
                  "shell"
                  "terminal"
                  "multiplexer"
                ];
                startupWMClass = "iskra";
              })
            ];

            inherit (libs) buildInputs;

            # `iskra-cli` tests build throwaway git repos and worktrees (fork / review), and carry
            # direnv permissions between them. A GUI scenario runs `contrib/nvim` scripts in Neovim.
            # The shell integration is tested in a real zsh. The status hook looks for its terminal
            # with `ps`, and its test takes that away with `setsid`. The Pi scenarios run the
            # extension in Node.js, which only the tests see: nothing installed refers to it. The
            # hook of `contrib/agy` reads JSON with `jq`.
            nativeCheckInputs = [
              pkgs.jq
              pkgs.nodejs-slim_24
              pkgs.procps
              pkgs.util-linux
              pkgs.git
              pkgs.direnv
              pkgs.neovim-unwrapped
              pkgs.zsh
            ];

            # The GUI's headless scenarios and text-shaping tests need a font, and the sandbox
            # has none. Pin one so they run here with the same cell metrics on every machine.
            # (macOS reads its system font folders and no fontconfig.)
            preCheck = lib.optionalString isLinux ''
              export FONTCONFIG_FILE=${
                pkgs.makeFontsConf { fontDirectories = [ pkgs.dejavu_fonts ]; }
              }
            '';

            # Claude Code plugin (hooks + skills) from the same commit as the binary, with its
            # hooks pinned to this build's `iskra` (still overridable with $ISKRA_BIN).
            postInstall = ''
              # zsh shell integration (OSC 133 prompt marks + OSC 7 cwd).
              install -Dm644 contrib/shell/iskra.plugin.zsh \
                "$out/share/zsh/plugins/iskra/iskra.plugin.zsh"
              # zsh completion, on fpath in any profile the package is installed in.
              install -Dm644 contrib/shell/site-functions/_iskra \
                "$out/share/zsh/site-functions/_iskra"

              # Neovim integration shims (follow mode, smart-splits, claudecode bridge, annotate).
              for f in contrib/nvim/*.lua; do
                install -Dm644 "$f" "$out/share/iskra/nvim/$(basename "$f")"
              done

              # yazi plugin: state and methods of its pane.
              install -Dm644 contrib/yazi/iskra.yazi/main.lua \
                "$out/share/iskra/yazi/iskra.yazi/main.lua"

              # lua-language-server types for `config.lua` (ADR-0022).
              install -Dm644 contrib/lua/iskra.meta.lua "$out/share/iskra/lua/iskra.meta.lua"

              # Custom shaders that run as shipped (`[shader] path`, ADR-0019), with their licences.
              for f in contrib/shaders/*; do
                install -Dm644 "$f" "$out/share/iskra/shaders/$(basename "$f")"
              done

              plugin="$out/share/iskra/claude-plugin"
              mkdir -p "$(dirname "$plugin")"
              cp -r contrib/claude-plugin "$plugin"
              for f in "$plugin"/hooks/*.sh; do
                substituteInPlace "$f" \
                  --replace-fail 'ISKRA_BIN="''${ISKRA_BIN:-iskra}"' "ISKRA_BIN=\"\''${ISKRA_BIN:-$out/bin/iskra}\""
              done

              # Pi extension, with the same skills as the plugin. Pi brings the Node.js it runs in.
              pi="$out/share/iskra/pi-extension"
              mkdir -p "$pi"
              cp -rL contrib/pi/{package.json,index.ts,iskra.ts,pane.ts,skills} "$pi/"
              substituteInPlace "$pi/iskra.ts" \
                --replace-fail 'process.env.ISKRA_BIN || "iskra"' "process.env.ISKRA_BIN || \"$out/bin/iskra\""

              # Antigravity CLI plugin. The hook is named by its full path: agy loads no plugin through
              # a link, only a `hooks.json`, and then runs it from where the link is.
              agy="$out/share/iskra/agy-plugin"
              mkdir -p "$agy"
              cp -r contrib/agy/{plugin.json,hooks.json,hooks} "$agy/"
              substituteInPlace "$agy/hooks/report.sh" \
                --replace-fail 'ISKRA_BIN="''${ISKRA_BIN:-iskra}"' "ISKRA_BIN=\"\''${ISKRA_BIN:-$out/bin/iskra}\""
              substituteInPlace "$agy/hooks.json" --replace-fail './hooks/' "$agy/hooks/"
            '';

            # iskra itself never depends on Node.js; an agent that needs it brings its own.
            disallowedRequisites = [ pkgs.nodejs-slim_24 ];

            postFixup = ''
              # Test tool for the Wayland smokes (`nix run .#e2e-wayland`, `.#e2e-mutter`), not for users' PATH.
              if [ -x "$out/bin/iskra-wlinput" ]; then
                mkdir -p "$out/libexec/iskra"
                mv "$out/bin/iskra-wlinput" "$out/libexec/iskra/"
              fi
            ''
            + lib.optionalString isLinux ''
              if [ -x "$out/bin/iskra-gui" ]; then
                patchelf --add-rpath "${lib.makeLibraryPath libs.runtimeLibs}" "$out/bin/iskra-gui"
              fi
            '';

            meta.mainProgram = "iskra-gui";
          };

          # The `iskra` CLI on its own, from the same build: `nix run .#cli -- config init`.
          cli = pkgs.runCommand "iskra-cli" { meta.mainProgram = "iskra"; } ''
            mkdir -p $out/bin
            ln -s ${self.packages.${pkgs.stdenv.hostPlatform.system}.iskra}/bin/iskra $out/bin/iskra
          '';

          # The plugin directory on its own, for a Claude Code plugin/marketplace list
          # (e.g. home-manager): `inputs.iskra.packages.<system>.claude-plugin`.
          claude-plugin = pkgs.runCommand "iskra-claude-plugin" { } ''
            cp -r ${self.packages.${pkgs.stdenv.hostPlatform.system}.iskra}/share/iskra/claude-plugin $out
          '';

          # The Pi extension on its own, for the `packages` or `extensions` of Pi's settings:
          # `inputs.iskra.packages.<system>.pi-extension`.
          pi-extension = pkgs.runCommand "iskra-pi-extension" { } ''
            cp -r ${self.packages.${pkgs.stdenv.hostPlatform.system}.iskra}/share/iskra/pi-extension $out
          '';

          # The Antigravity CLI plugin on its own, with the `jq` its hook needs. Link its `hooks.json`
          # to `~/.gemini/config/hooks.json`: `inputs.iskra.packages.<system>.agy-plugin`.
          agy-plugin = pkgs.runCommand "iskra-agy-plugin" { } ''
            from=${self.packages.${pkgs.stdenv.hostPlatform.system}.iskra}/share/iskra/agy-plugin
            cp -r $from $out
            chmod -R u+w $out
            substituteInPlace $out/hooks/report.sh \
              --replace-fail 'JQ_BIN="''${JQ_BIN:-jq}"' 'JQ_BIN="''${JQ_BIN:-${pkgs.lib.getExe pkgs.jq}}"'
            substituteInPlace $out/hooks.json --replace-fail "$from/" "$out/"
          '';

          # Agent-made TUIs (`contrib/tui`): `iskra-tui` and its Claude Code plugin at
          # `$out/share/iskra/tui-plugin`. Separate, so `iskra` never pulls in Node.js.
          tui = pkgs.callPackage ./nix/tui.nix {
            iskra = self.packages.${pkgs.stdenv.hostPlatform.system}.iskra;
          };
        }
      );

      # `imports = [ inputs.iskra.nixosModules.default ]; programs.iskra.enable = true;`
      nixosModules.iskra = {
        key = ./nix/nixos-module.nix;
        _file = ./nix/nixos-module.nix;
        imports = [ (import ./nix/nixos-module.nix self) ];
      };
      nixosModules.default = self.nixosModules.iskra;

      apps = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib;
          inherit (pkgs.stdenv.hostPlatform) isLinux;
          pkg = self.packages.${pkgs.stdenv.hostPlatform.system}.iskra;

          vtebenchRunner = pkgs.writeShellScript "iskra-vtebench" ''
            set -euo pipefail
            mode="auto"
            pass=()
            has_limit=0
            for arg in "$@"; do
              case "$arg" in
                --headless) mode="headless" ;;
                --live) mode="live" ;;
                --max-secs|--max-samples)
                  has_limit=1
                  pass+=("$arg")
                  ;;
                *) pass+=("$arg") ;;
              esac
            done

            if [ "$mode" = "auto" ]; then
              if [ -t 1 ]; then mode="live"; else mode="headless"; fi
            fi

            if [ "$mode" = "live" ]; then
              exec ${pkgs.vtebench}/bin/vtebench "''${pass[@]}"
            fi

            dat=$(${pkgs.coreutils}/bin/mktemp /tmp/iskra-vtebench-XXXXXX.dat)
            trap '${pkgs.coreutils}/bin/rm -f "$dat"' EXIT
            extra=()
            if [ "$has_limit" -eq 0 ]; then
              extra+=(--max-secs 3)
            fi

            ${pkg}/bin/iskra-bench --cols 120 --rows 48 --exec -- \
              ${pkgs.vtebench}/bin/vtebench --silent --dat "$dat" "''${extra[@]}" "''${pass[@]}"

            if [ ! -s "$dat" ]; then
              echo "iskra-vtebench: no DAT output produced" >&2
              exit 1
            fi

            ${pkgs.gawk}/bin/awk '
              BEGIN {
                printf "%-32s %7s %10s %10s %10s %10s\n", "vtebench", "samples", "min(ms)", "p50(ms)", "mean(ms)", "max(ms)"
                for (i = 0; i < 84; i++) printf "-"
                printf "\n"
              }
              NR == 1 {
                for (i = 1; i <= NF; i++) {
                  gsub(/"/, "", $i)
                  name[i] = $i
                }
                ncols = NF
                next
              }
              {
                for (i = 1; i <= NF; i++) {
                  # vtebench pads shorter columns with 0 in its multi-column DAT output.
                  if ($i != "" && $i != "-" && ($i + 0) > 0) {
                    c = ++cnt[i]
                    val[i, c] = $i + 0
                    sum[i] += $i + 0
                  }
                }
              }
              END {
                for (i = 1; i <= ncols; i++) {
                  n = cnt[i]
                  if (n == 0) continue
                  for (a = 1; a <= n; a++) {
                    for (b = a + 1; b <= n; b++) {
                      if (val[i, b] < val[i, a]) {
                        t = val[i, a]; val[i, a] = val[i, b]; val[i, b] = t
                      }
                    }
                  }
                  p50 = val[i, int((n + 1) / 2)]
                  printf "%-32s %7d %10.2f %10.2f %10.2f %10.2f\n", name[i], n, val[i, 1], p50, sum[i] / n, val[i, n]
                }
              }
            ' "$dat"
          '';

          # A headless compositor, lavapipe and a pinned font, so it runs the same with or without a
          # GPU or a desktop session. Artifacts go to $ISKRA_E2E_OUT/<name> (default target/<name>).
          e2eRunner =
            name: script: tools:
            pkgs.writeShellScript "iskra-${name}" ''
              export PATH=${
                pkgs.lib.makeBinPath (
                  [
                    pkgs.bash
                    pkgs.coreutils
                    pkgs.diffutils
                    pkgs.gnugrep
                    pkgs.gnused
                  ]
                  ++ tools
                )
              }:$PATH
              export ISKRA_BIN_DIR=${pkg}/bin
              export ISKRA_WLINPUT=${pkg}/libexec/iskra/iskra-wlinput
              export FONTCONFIG_FILE=${pkgs.makeFontsConf { fontDirectories = [ pkgs.dejavu_fonts ]; }}
              if [ -z "''${VK_ICD_FILENAMES:-}" ]; then
                for icd in ${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.*.json; do
                  if [ -f "$icd" ]; then
                    export VK_ICD_FILENAMES="$icd"
                    break
                  fi
                done
              fi
              # mutter draws with GL. The host's driver, built against other libraries, can crash it.
              export LIBGL_ALWAYS_SOFTWARE=1
              export __EGL_VENDOR_LIBRARY_FILENAMES=${pkgs.mesa}/share/glvnd/egl_vendor.d/50_mesa.json
              export GBM_BACKENDS_PATH=${pkgs.mesa}/lib/gbm LIBGL_DRIVERS_PATH=${pkgs.mesa}/lib/dri
              exec ${pkgs.bash}/bin/bash ${script} "$@"
            '';
          e2eWaylandRunner = e2eRunner "e2e-wayland" ./crates/iskra-wlinput/e2e-wayland.sh [
            pkgs.sway
            pkgs.grim
            pkgs.wl-clipboard
            pkgs.openssh
            pkgs.zsh
          ];
          e2eMutterRunner = e2eRunner "e2e-mutter" ./crates/iskra-wlinput/e2e-mutter.sh [
            pkgs.mutter
            pkgs.dbus
          ];

          notcursesRunner = pkgs.writeShellScript "iskra-notcurses-bench" ''
            set -euo pipefail
            mode="auto"
            pass=()
            for arg in "$@"; do
              case "$arg" in
                --headless) mode="headless" ;;
                --live) mode="live" ;;
                *) pass+=("$arg") ;;
              esac
            done

            if [ "$mode" = "auto" ]; then
              if [ -t 1 ]; then mode="live"; else mode="headless"; fi
            fi

            if [ "$mode" = "live" ]; then
              exec ${pkgs.notcurses}/bin/notcurses-demo -c -d 0 -p ${pkgs.notcurses}/share/notcurses "''${pass[@]}"
            fi

            ${pkg}/bin/iskra-bench --cols 120 --rows 48 --dump-screen --exec -- \
              ${pkgs.notcurses}/bin/notcurses-demo -c -d 0 -p ${pkgs.notcurses}/share/notcurses "''${pass[@]}"
          '';
        in
        {
          default = {
            type = "app";
            program = "${pkg}/bin/iskra-gui";
            meta.description = "iskra GPU terminal emulator";
          };
          bench = {
            type = "app";
            program = "${pkg}/bin/iskra-bench";
            meta.description = "iskra headless performance benchmark and regression gate";
          };
          vtebench = {
            type = "app";
            program = "${vtebenchRunner}";
            meta.description = "Run alacritty/vtebench live in terminal or headlessly through iskra-server";
          };
          notcurses-bench = {
            type = "app";
            program = "${notcursesRunner}";
            meta.description = "Run notcurses-demo (-c -d 0) live in terminal or headlessly through iskra-server";
          };
        }
        // lib.optionalAttrs isLinux {
          e2e-wayland = {
            type = "app";
            program = "${e2eWaylandRunner}";
            meta.description = "Smoke of iskra-gui under headless sway with lavapipe (Slice 9G)";
          };
          e2e-mutter = {
            type = "app";
            program = "${e2eMutterRunner}";
            meta.description = "Keyboard smoke of iskra-gui under headless mutter, GNOME's compositor";
          };
        }
      );

      checks = forAllSystems (
        pkgs:
        let
          inherit (pkgs.stdenv.hostPlatform) isLinux;
          pkg = self.packages.${pkgs.stdenv.hostPlatform.system}.iskra;

          # A minimal system with the module on, evaluated (not built) for the check below.
          # Importing both `default` and `iskra` also verifies module deduplication (`key`).
          moduleSystem = nixpkgs.lib.nixosSystem {
            modules = [
              self.nixosModules.default
              self.nixosModules.iskra
              {
                nixpkgs.pkgs = pkgs;
                boot.loader.grub.enable = false;
                fileSystems."/" = {
                  device = "none";
                  fsType = "tmpfs";
                };
                system.stateVersion = "25.11";
                programs.zsh.enable = true;
                programs.iskra = {
                  enable = true;
                  defaultTerminal = true;
                  claudeCode = {
                    enable = true;
                    package = fakeClaude;
                    tui.enable = true;
                  };
                  pi = {
                    enable = true;
                    package = fakePi;
                    tui.enable = true;
                  };
                };
              }
            ];
          };
          moduleConfig = moduleSystem.config;

          # Stands in for (unfree) claude-code: prints the arguments it was run with.
          fakeClaude = pkgs.writeShellScriptBin "claude" ''echo "$@"'';
          fakePi = pkgs.writeShellScriptBin "pi" ''echo "$@"'';
          piWrapper = pkgs.lib.findFirst (
            p: (p.name or "") == "pi-iskra"
          ) (throw "programs.iskra.pi added no pi wrapper") moduleConfig.environment.systemPackages;
          claudeWrapper = pkgs.lib.findFirst (
            p: (p.name or "") == "claude-code-iskra"
          ) (throw "programs.iskra.claudeCode added no claude wrapper") moduleConfig.environment.systemPackages;
        in
        # The NixOS module is checked where there is a NixOS.
        pkgs.lib.filterAttrs (name: _: isLinux || name != "nixos-module") {
          # `nix flake check` builds `checks` (including cargo test via buildRustPackage)
          # rather than only evaluating `packages`.
          iskra-package = pkg;

          # The NixOS module wires up what it promises, and the store paths docs/install.md points
          # configs at exist.
          nixos-module =
            assert moduleConfig.hardware.graphics.enable;
            assert builtins.elem pkg moduleConfig.environment.systemPackages;
            assert moduleConfig.environment.sessionVariables.TERMINAL == "iskra-gui";
            assert (claudeWrapper.meta.priority or 0) < 0;
            assert (piWrapper.meta.priority or 0) < 0;
            pkgs.runCommand "iskra-nixos-module" { } ''
              set -eu
              test -f ${moduleConfig.programs.iskra.package}/share/iskra/nvim/smart-splits-iskra.lua
              test -f ${moduleConfig.programs.iskra.package}/share/iskra/claude-plugin/.claude-plugin/plugin.json
              test -f ${moduleConfig.programs.iskra.package}/share/iskra/claude-plugin/.claude-plugin/marketplace.json
              grep -qF 'source ${pkg}/share/zsh/plugins/iskra/iskra.plugin.zsh' \
                ${pkgs.writeText "zsh-init" moduleConfig.programs.zsh.interactiveShellInit}
              grep -qx 'StartupWMClass=iskra' ${pkg}/share/applications/iskra.desktop
              grep -qx 'Exec=iskra-gui' ${pkg}/share/applications/iskra.desktop

              # `claude` loads the plugin from this build and passes the user's arguments on.
              args=$(${claudeWrapper}/bin/claude -p hello)
              tui=${moduleConfig.programs.iskra.claudeCode.tui.package}
              test "$args" = "--plugin-dir ${pkg}/share/iskra/claude-plugin --plugin-dir $tui/share/iskra/tui-plugin -p hello"

              # So does `pi`, except for its subcommands, which have to come first.
              args=$(${piWrapper}/bin/pi --session abc)
              test "$args" = "--extension ${pkg}/share/iskra/pi-extension --skill $tui/share/iskra/tui-plugin/skills/tui --session abc"
              test "$(${piWrapper}/bin/pi install ./x)" = "install ./x"
              test "$(${piWrapper}/bin/pi)" = "--extension ${pkg}/share/iskra/pi-extension --skill $tui/share/iskra/tui-plugin/skills/tui"
              touch $out
            '';

          # Each binary names its release and the commit the flake passed in, without a desktop.
          version = pkgs.runCommand "iskra-version" { } ''
            set -eu
            for bin in iskra iskra-gui iskra-server; do
              ${pkg}/bin/$bin --version | tee line
              grep -qE "^$bin ${pkgs.lib.escapeRegex pkg.version} \\(${pkg.ISKRA_COMMIT}(, )?protocol v[0-9]+\\)\$" line
            done
            touch $out
          '';

          # Presses Tab in a real zsh with the installed completion function.
          zsh-completion =
            pkgs.runCommand "iskra-zsh-completion"
              {
                nativeBuildInputs = [
                  pkgs.zsh
                  pkgs.git
                  pkg
                ];
              }
              ''
                zsh -f ${./contrib/shell/test-completion.zsh} ${pkg}/share/zsh/site-functions
                touch $out
              '';

          # The installed Pi extension under Pi's events, with a stand-in for `iskra`, plus checks
          # on the installed layout and the pinned `iskra` store path.
          pi-extension =
            pkgs.runCommand "iskra-pi-extension-check"
              {
                nativeBuildInputs = [ pkgs.nodejs-slim_24 ];
                extension = self.packages.${pkgs.stdenv.hostPlatform.system}.pi-extension;
              }
              ''
                set -eu
                cp -r "$extension" pi
                chmod -R u+w pi
                cp -r ${./contrib/pi/test} pi/test
                HOME=$PWD node --test pi/test/extension.test.ts
                test -f "$extension/skills/merge/SKILL.md"
                test ! -e "$extension/test"
                test -z "$(find "$extension" -type l)"
                grep -qF 'process.env.ISKRA_BIN || "${pkg}/bin/iskra"' "$extension/iskra.ts"
                touch $out
              '';

          # The installed hook of the Antigravity CLI plugin, run by the path its `hooks.json` names,
          # brings its `jq` and reads the reply; `iskra` is pinned, and a stand-in here.
          agy-plugin =
            pkgs.runCommand "iskra-agy-plugin-check"
              {
                nativeBuildInputs = [ pkgs.jq ];
                plugin = self.packages.${pkgs.stdenv.hostPlatform.system}.agy-plugin;
              }
              ''
                set -eu
                hook=$(jq -r '.iskra.Stop[0].command' "$plugin/hooks.json")
                test "$hook" = "$plugin/hooks/report.sh"
                test ! -e "$plugin/test"
                grep -qF 'ISKRA_BIN="''${ISKRA_BIN:-${pkg}/bin/iskra}"' "$hook"

                cat > iskra <<'EOF'
                #!${pkgs.runtimeShell}
                echo "$@" >> calls
                case "$*" in *--stdin) cat >> calls ;; esac
                EOF
                chmod +x iskra
                echo '{"type":"USER_INPUT","content":"q"}
                {"type":"PLANNER_RESPONSE","content":"the reply"}' > transcript
                jq -nc '{hookEventName: "Stop", conversationId: "c", lastUserInput: "q", cwd: "/w",
                  transcriptPath: "transcript"}' > input
                test "$(PATH=${pkgs.coreutils}/bin ISKRA_PANE=1 ISKRA_BIN=$PWD/iskra "$hook" < input)" = '{}'
                grep -qE '^set-agent-session --app antigravity --id c .* --owner [0-9]+$' calls
                grep -qx 'the reply' calls
                touch $out
              '';

          # The packaged helper checks and draws a spec off-screen, and the prompt it gives agents
          # asks for real data, not json-render's made-up samples. `show`, which `open` runs in the
          # pane, starts with no terminal and no iskra: it takes a patch from the feed, and Enter
          # on the focused button ends it with the outcome.
          tui =
            let
              tui = self.packages.${pkgs.stdenv.hostPlatform.system}.tui;
            in
            pkgs.runCommand "iskra-tui-check" { } ''
              set -eu
              # `set -e` does not count a command that starts with `!`.
              fails() { if "$@"; then echo "did not fail: $*" >&2; exit 1; fi; }
              ${tui}/bin/iskra-tui check ${./contrib/tui/examples/approve.json}
              ${tui}/bin/iskra-tui preview ${./contrib/tui/examples/approve.json} --size 60x12 > screen
              grep -q 'No checks have run yet.' screen
              grep -q '\[ Merge \]' screen
              ${tui}/bin/iskra-tui prompt > prompt
              grep -q 'Show only real data' prompt
              fails grep -qi 'realistic sample data' prompt
              echo '{"root":"x","elements":{"x":{"type":"Nope","props":{},"children":[]}}}' > bad.json
              fails ${tui}/bin/iskra-tui check bad.json
              fails grep -q 'secret' prompt
              grep -q 'iskra input --password' prompt
              echo '{"root":"x","elements":{"x":{"type":"Input","props":{"agent":"secret"},"children":[]}}}' > secret.json
              fails ${tui}/bin/iskra-tui check secret.json 2>refused
              grep -q 'elements.x: .*iskra input --password' refused
              echo '{"op":"replace","path":"/state/branch","value":"feat/parser"}' > feed.jsonl
              printf '\r' | ${tui.nodejs}/bin/node ${tui}/share/iskra/tui-plugin/app.ts show \
                ${./contrib/tui/examples/approve.json} outcome.json --feed feed.jsonl > shown
              grep -q 'Merge feat/parser into main?' shown
              grep -q '"result":"merge"' outcome.json
              grep -q '"branch":"feat/parser"' outcome.json
              test -f ${tui}/share/iskra/tui-plugin/.claude-plugin/plugin.json
              test -f ${tui}/share/iskra/tui-plugin/skills/tui/SKILL.md

              # With a bridge to the pane that is slow to pass on the answer to `exit`.
              mkfifo keys
              exec 9<>keys
              cat > slow <<'EOF'
              #!${pkgs.runtimeShell}
              echo '{"type":"call","id":7,"method":"exit","params":{"result":"done"}}'
              while read -r line; do
                case "$line" in *'"id":7'*) sleep 0.3; echo "$line" ;; esac
              done > passed-on
              EOF
              chmod +x slow
              ISKRA_PANE=1 ISKRA_BIN=./slow ${tui.nodejs}/bin/node \
                ${tui}/share/iskra/tui-plugin/app.ts show ${./contrib/tui/examples/approve.json} \
                closed.json <&9 > /dev/null
              grep -q '"result":"done"' closed.json
              sleep 1
              grep -q '"closing":true' passed-on

              # With one that makes the other calls, and presses the button at the end.
              cat > calls <<'EOF'
              #!${pkgs.runtimeShell}
              ask() { # ask <id> <method> <params>
                echo "{\"type\":\"call\",\"id\":$1,\"method\":\"$2\",\"params\":$3}"
                while read -r line; do
                  echo "$line" >> replies
                  case "$line" in "{\"id\":$1,"*) return ;; esac
                done
                exit 1
              }
              id=1
              ask $id snapshot '{}'
              while tail -n 1 replies | grep -q '"not_ready"'; do
                sleep 0.05
                id=$((id + 1))
                ask $id snapshot '{}'
              done
              ask 1001 patch '{"op":"replace","path":"/state/branch","value":"patched"}'
              until ask $((id += 1)) snapshot '{}' && tail -n 1 replies | grep -q 'Merge patched'; do
                sleep 0.05
              done
              ask 1002 nosuch '{}'
              ask 1003 patch '{}'
              ask 1005 patch '{"op":"replace","path":"nonsense","value":1}'
              ask 1004 act '{"ref":"merge","action":"activate"}'
              EOF
              chmod +x calls
              ISKRA_PANE=1 ISKRA_BIN=./calls timeout 60 ${tui.nodejs}/bin/node \
                ${tui}/share/iskra/tui-plugin/app.ts show ${./contrib/tui/examples/approve.json} \
                pressed.json <&9 > /dev/null
              grep -q '"result":"merge"' pressed.json
              grep -q '"branch":"patched"' pressed.json
              grep '^{"id":1,' replies | grep -q 'not_ready\|"ref":"merge"'
              grep -q '^{"id":1001,"result":{"applied":1,' replies
              grep -q '^{"id":1005,"result":{"applied":0,"ignored":\["nonsense"\]' replies
              grep -q '^{"id":1002,"code":"unknown_method"' replies
              grep -q '^{"id":1003,"code":"invalid_params"' replies
              grep '"type":"set_state"' replies | grep -q '"branch":"patched"'

              # With one that ends before the person answers.
              cat > gone <<'EOF'
              #!${pkgs.runtimeShell}
              exec <&-
              sleep 0.5
              echo '{"op":"replace","path":"/state/branch","value":"later"}' >> live
              sleep 1
              printf '\r' > keys
              sleep 0.5
              EOF
              chmod +x gone
              touch live
              ISKRA_PANE=1 ISKRA_BIN=./gone ${tui.nodejs}/bin/node \
                ${tui}/share/iskra/tui-plugin/app.ts show ${./contrib/tui/examples/approve.json} \
                answered.json --feed live <&9 > /dev/null
              grep -q '"result":"merge"' answered.json
              grep -q '"branch":"later"' answered.json

              # The progress template draws with no data, and `preview --feed` draws the state a
              # feed leaves. The skill's short reference names every component the helper has.
              examples=${tui}/share/iskra/tui-plugin/examples
              ${tui}/bin/iskra-tui preview $examples/progress.json --size 100x30 > empty
              grep -q 'Nothing has run yet.' empty
              grep -q 'No rows yet.' empty
              grep -q 'A Meter.s .value. goes from 0 to 1' prompt
              for name in $(sed -n 's/^- \([A-Z][A-Za-z]*\): .*/\1/p' prompt); do
                grep -q "^- \*\*$name\*\*" ${tui}/share/iskra/tui-plugin/skills/tui/SKILL.md
              done

              # The cargo feed, against a cargo that prints what libtest prints for one target
              # with a passing, a failing and an ignored test.
              mkdir fake
              cat > fake/cargo <<'EOF'
              #!${pkgs.runtimeShell}
              target='     Running unittests src/lib.rs (target/debug/deps/demo-0123456789abcdef)'
              case "$*" in
                *--no-fail-fast*--no-fail-fast*)
                  echo "error: the argument '--no-fail-fast' cannot be used multiple times" >&2
                  exit 1
                  ;;
                *--no-run*) echo '   Compiling demo v0.1.0 (/src/demo)' >&2 ;;
                *slow*--list*)
                  touch listing
                  sleep 60
                  ;;
                *--list*)
                  echo "$target" >&2
                  printf '%s: test\n' tests::passes tests::fails tests::skipped
                  ;;
                *slow*) touch started-anyway ;;
                *broken*)
                  echo 'error: could not find what to run' >&2
                  exit 1
                  ;;
                *)
                  echo "$target" >&2
                  printf '%s\n' "" 'running 3 tests' 'test tests::passes ... ok' \
                    'test tests::fails ... FAILED' 'test tests::skipped ... ignored' "" 'failures:' "" \
                    '---- tests::fails stdout ----' 'assertion failed: left == right' "" \
                    'test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s'
                  exit 101
                  ;;
              esac
              EOF
              chmod +x fake/cargo
              code=0
              PATH="$PWD/fake:$PATH" $examples/cargo-test.ts run.feed -p demo > summary || code=$?
              test "$code" = 101
              grep -q '"failedTests":\["demo :: tests::fails"\]' summary
              ${tui}/bin/iskra-tui preview $examples/progress.json --feed run.feed --size 100x40 > ran
              grep -q 'cargo test -p demo' ran
              grep -q '3/3 tests · 1 passed · 1 failed · 1 ignored' ran
              grep -q '✗ demo :: tests::fails' ran
              grep -q 'assertion failed: left == right' ran
              grep -q 'FAILED  tests::fails' ran

              # A flag the feed adds itself, and a cargo that fails before the first target.
              code=0
              PATH="$PWD/fake:$PATH" $examples/cargo-test.ts flag.feed -p demo --no-fail-fast > summary || code=$?
              test "$code" = 101
              grep -q '"done":3' summary
              code=0
              PATH="$PWD/fake:$PATH" $examples/cargo-test.ts broken.feed -p broken > summary || code=$?
              test "$code" = 1
              ${tui}/bin/iskra-tui preview $examples/progress.json --feed broken.feed --size 100x40 > ran
              grep -q 'could not find what to run' ran

              # Stopped while it lists the tests, with a sidebar that takes a while to clear.
              printf '#!${pkgs.runtimeShell}\nsleep 1\n' > sidebar
              chmod +x sidebar
              PATH="$PWD/fake:$PATH" ISKRA_PANE=1 ISKRA_BIN=./sidebar \
                $examples/cargo-test.ts slow.feed -p slow > summary &
              until test -e listing; do sleep 0.05; done
              kill -TERM $!
              code=0
              wait $! || code=$?
              test "$code" = 143
              test ! -e started-anyway
              touch $out
            '';

          iskra-fmt = pkgs.runCommand "iskra-fmt" { nativeBuildInputs = [ pkgs.rustfmt ]; } ''
            cd ${./.}
            find crates -name '*.rs' -print0 | xargs -0 rustfmt --edition 2024 --check
            touch $out
          '';

          iskra-clippy = pkg.overrideAttrs (old: {
            pname = "iskra-clippy";
            nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [ pkgs.clippy ];
            buildPhase = ''
              runHook preBuild
              cargo clippy --workspace --all-targets -- -D warnings
              runHook postBuild
            '';
            doCheck = false;
            installPhase = ''
              touch $out
            '';
          });
        }
      );

      devShells = forAllSystems (
        pkgs:
        let
          libs = mkNativeLibs pkgs;
        in
        {
          default = pkgs.mkShell (
            {
              packages = [
                pkgs.rustc
                pkgs.cargo
                pkgs.clippy
                pkgs.rustfmt
                pkgs.rust-analyzer
                pkgs.pkg-config
                pkgs.clang
                pkgs.git
                pkgs.direnv
                pkgs.neovim-unwrapped
                pkgs.zsh
                pkgs.vtebench
                pkgs.notcurses
                # `contrib/tui`: Node.js to work on it, and `iskra-tui` for an agent in this shell.
                pkgs.nodejs_24
                # `contrib/agy`: its hook reads JSON.
                pkgs.jq
                (pkgs.callPackage ./nix/tui.nix { })
              ]
              ++ libs.buildInputs;

              # Expose dlopen'd Wayland/GPU/XKB libs to `cargo run` inside `nix develop` (Linux;
              # empty on macOS).
              LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath libs.runtimeLibs;
              # Link the same libzstd as the package build, instead of compiling zstd-sys's copy.
              ZSTD_SYS_USE_PKG_CONFIG = "1";
              # For bindgen if/when generating C FFI bindings against libghostty-vt or Wayland headers.
              LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
              RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            }
            # Link with lld for faster rebuilds. The wrapped one, since a bare `ld.lld` leaves out the
            # rpath to the libraries above. Dev shell only: the package and the checks keep the
            # default linker. A `RUSTFLAGS` of your own replaces this. Linux only: this lld links
            # ELF, and macOS keeps its own linker.
            // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
              "CARGO_TARGET_${pkgs.stdenv.hostPlatform.rust.cargoEnvVarTarget}_RUSTFLAGS" =
                "-Clink-arg=--ld-path=${pkgs.llvmPackages.bintools}/bin/ld.lld";
            }
          );
        }
      );
    };
}
