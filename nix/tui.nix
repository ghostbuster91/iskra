# Agent-made TUIs (`contrib/tui`): the `iskra-tui` helper and the `iskra-tui` Claude Code plugin
# (skill + helper), with Node.js and the json-render packages from the store. Kept out of the
# `iskra` package so iskra itself never depends on Node.js.
#
# `pkgs.callPackage ./tui.nix { iskra = <the iskra package>; }`; the plugin directory is
# `$out/share/iskra/tui-plugin` (`claude --plugin-dir`). With `iskra = null` the helper runs the
# `iskra` on PATH: the dev shell uses that, so it needs no build of iskra and talks to the daemon of
# the `iskra` you run.
{
  lib,
  buildNpmPackage,
  coreutils,
  nodejs_24,
  runtimeShell,
  iskra ? null,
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
    cp -r .claude-plugin skills bin examples app.ts package.json node_modules "$root/"
    substituteInPlace "$root/bin/iskra-tui" \
      --replace-fail '#!/usr/bin/env sh' $'#!${runtimeShell}\nPATH="${coreutils}/bin''${PATH:+:$PATH}"' \
      --replace-fail 'ISKRA_TUI_NODE="''${ISKRA_TUI_NODE:-node}"' 'ISKRA_TUI_NODE="''${ISKRA_TUI_NODE:-${nodejs_24}/bin/node}"'
    ${lib.optionalString (iskra != null) ''
      substituteInPlace "$root/bin/iskra-tui" \
        --replace-fail 'ISKRA_BIN="''${ISKRA_BIN:-iskra}"' 'ISKRA_BIN="''${ISKRA_BIN:-${iskra}/bin/iskra}"'
    ''}
    # The feed examples run on the same Node.js as the helper.
    substituteInPlace "$root"/examples/*.ts --replace-fail '#!/usr/bin/env node' '#!${nodejs_24}/bin/node'
    mkdir -p "$out/bin"
    ln -s "$root/bin/iskra-tui" "$out/bin/iskra-tui"
    runHook postInstall
  '';

  meta = {
    description = "TUIs an agent writes as json-render specs, opened beside its iskra pane";
    mainProgram = "iskra-tui";
  };
}
