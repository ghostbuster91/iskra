{
  description = "iskra — native Linux GPU terminal emulator and persistent multiplexer";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      mkNativeLibs =
        pkgs: {
          # Link-time C libraries for VT emulation, Wayland input, GPU rendering, and text shaping.
          # If you need a newer libghostty-vt than nixpkgs carries, add
          # `inputs.ghostty.url = "github:ghostty-org/ghostty"` and swap in
          # `inputs.ghostty.packages.${system}.libghostty-vt`.
          buildInputs = with pkgs; [
            libghostty-vt
            wayland
            libxkbcommon
            vulkan-loader
            libGL # libglvnd: provides both libGL and libEGL
            fontconfig
            freetype
            harfbuzz
          ];

          # Libraries loaded via dlopen at runtime by Wayland / wgpu / EGL stacks.
          runtimeLibs = with pkgs; [
            wayland
            libxkbcommon
            vulkan-loader
            libGL
          ];
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          libs = mkNativeLibs pkgs;
        in
        {
          default = self.packages.${pkgs.stdenv.hostPlatform.system}.iskra;

          iskra = pkgs.rustPlatform.buildRustPackage {
            pname = "iskra";
            version = "0.0.0";
            src = ./.;

            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
            ];

            inherit (libs) buildInputs;

            postFixup = ''
              if [ -x "$out/bin/iskra-gui" ]; then
                wrapProgram "$out/bin/iskra-gui" \
                  --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath libs.runtimeLibs}"
              fi
            '';

            meta.mainProgram = "iskra-gui";
          };
        }
      );

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.iskra}/bin/iskra-gui";
          meta.description = "iskra Wayland + GPU terminal emulator";
        };
        bench = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.iskra}/bin/iskra-bench";
          meta.description = "iskra headless performance benchmark and regression gate";
        };
      });

      checks = forAllSystems (
        pkgs:
        let
          pkg = self.packages.${pkgs.stdenv.hostPlatform.system}.iskra;
        in
        {
          # `nix flake check` builds `checks` (including cargo test via buildRustPackage)
          # rather than only evaluating `packages`.
          iskra-package = pkg;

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
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.pkg-config
              pkgs.clang
              pkgs.git
            ]
            ++ libs.buildInputs;

            # Expose dlopen'd Wayland/GPU/XKB libs to `cargo run` inside `nix develop`.
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath libs.runtimeLibs;
            # For bindgen if/when generating C FFI bindings against libghostty-vt or Wayland headers.
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          };
        }
      );
    };
}
