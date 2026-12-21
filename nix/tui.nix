# Agent-made TUIs (`contrib/tui`): the `iskra-tui` helper and the `iskra-tui` Claude Code plugin
# (skill + MCP server), with Node.js and the json-render packages from the store. Kept out of the
# `iskra` package so iskra itself never depends on Node.js.
#
# `pkgs.callPackage ./tui.nix { iskra = <the iskra package>; }`; the plugin directory is
# `$out/share/iskra/tui-plugin` (`claude --plugin-dir`).
{
  lib,
  buildNpmPackage,
  coreutils,
  nodejs_24,
  runtimeShell,
  iskra,
}:
buildNpmPackage {
  pname = "iskra-tui";
  version = (lib.importJSON ../contrib/tui/package.json).version;
  src = ../contrib/tui;

  npmDepsHash = "sha256-m4QiVAppgdXZpyuDeIt9itWJSp9ezZJn+m47lrfjAaM=";
  nodejs = nodejs_24;
  npmFlags = [ "--ignore-scripts" ];
  # app.ts runs as TypeScript on Node.js 24; there is nothing to build.
  dontNpmBuild = true;

  installPhase = ''
    runHook preInstall
    root="$out/share/iskra/tui-plugin"
    mkdir -p "$root"
    cp -r .claude-plugin skills bin app.ts package.json node_modules "$root/"
    substituteInPlace "$root/bin/iskra-tui" \
      --replace-fail '#!/usr/bin/env sh' $'#!${runtimeShell}\nPATH="${coreutils}/bin''${PATH:+:$PATH}"' \
      --replace-fail 'ISKRA_BIN="''${ISKRA_BIN:-iskra}"' 'ISKRA_BIN="''${ISKRA_BIN:-${iskra}/bin/iskra}"' \
      --replace-fail 'ISKRA_TUI_NODE="''${ISKRA_TUI_NODE:-node}"' 'ISKRA_TUI_NODE="''${ISKRA_TUI_NODE:-${nodejs_24}/bin/node}"'
    mkdir -p "$out/bin"
    ln -s "$root/bin/iskra-tui" "$out/bin/iskra-tui"
    runHook postInstall
  '';

  meta = {
    description = "TUIs an agent writes as json-render specs, opened beside its iskra pane";
    mainProgram = "iskra-tui";
  };
}
