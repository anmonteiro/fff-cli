{
  description = "fff-tui experimental Rust port";

  nixConfig = {
    extra-substituters = "https://anmonteiro.nix-cache.workers.dev";
    extra-trusted-public-keys = "ocaml.nix-cache.com-1:/xI2h2+56rwFfKyyFVbkJSeGqSIYMC/Je+7XXqGKDIY=";
  };

  inputs = {
    nixpkgs.url = "github:nix-ocaml/nix-overlays";
    fff = {
      url = "github:dmtrKovalenko/fff.nvim";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      fff,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      # Nixpkgs 26.11 dropped x86_64-darwin, so nix-overlays no longer has
      # legacyPackages for it. Keep the name above and skip systems that cannot evaluate.
      supportedSystems = builtins.filter (system: nixpkgs.legacyPackages ? ${system}) systems;
      forAllSystems = f: nixpkgs.lib.genAttrs supportedSystems (system: f nixpkgs.legacyPackages.${system});

      # Drop fff.nvim git sources so Cargo uses the vendored checkout in .nix-fff.
      # Done in Nix, not in the source derivation, so foreign-system drvPaths can be
      # instantiated without building that derivation (importCargoLock reads the lock at eval time).
      fffCliLock =
        let
          lines = nixpkgs.lib.splitString "\n" (builtins.readFile ./Cargo.lock);
          kept = builtins.filter (
            line:
            !(nixpkgs.lib.hasPrefix ''source = "git+https://github.com/dmtrKovalenko/fff.nvim'' line)
          ) lines;
        in
        nixpkgs.lib.concatStringsSep "\n" kept;
    in
    {
      sources = {
        fff = fff.outPath;
      };

      packages = forAllSystems (pkgs: {
        fff-mcp = fff.outputs.packages.${pkgs.stdenv.hostPlatform.system}.fff-mcp;
        fff-nvim = fff.outputs.packages.${pkgs.stdenv.hostPlatform.system}.fff-nvim;

        default =
          let
            nixSrc = pkgs.runCommand "fff-cli-src" { nativeBuildInputs = [ pkgs.python3 ]; } ''
              cp -R ${self} "$out"
              chmod -R +w "$out"
              cp -R ${fff.outPath} "$out/.nix-fff"
              chmod -R +w "$out/.nix-fff"

              python - "$out/Cargo.toml" <<'PY'
              from pathlib import Path
              import re
              import sys

              cargo_toml = Path(sys.argv[1])

              cargo_toml.write_text(
                  re.sub(
                      r'^fff = \{ package = "fff-search", git = "https://github.com/dmtrKovalenko/fff\.nvim", (?:branch|rev) = "[^"]+"',
                      'fff = { package = "fff-search", path = ".nix-fff/crates/fff-core"',
                      re.sub(
                          r'^fff-query-parser = \{ git = "https://github.com/dmtrKovalenko/fff\.nvim", package = "fff-query-parser", (?:branch|rev) = "[^"]+" \}$',
                          'fff-query-parser = { package = "fff-query-parser", path = ".nix-fff/crates/fff-query-parser" }',
                          cargo_toml.read_text(),
                          flags=re.MULTILINE,
                      ),
                      flags=re.MULTILINE,
                  )
              )
              PY
              cp ${builtins.toFile "Cargo.lock" fffCliLock} "$out/Cargo.lock"
            '';
          in
          pkgs.rustPlatform.buildRustPackage {
            pname = "fff-cli";
            version = "0.1.0";
            src = nixSrc;
            cargoLock = {
              lockFileContents = fffCliLock;
            };

            nativeBuildInputs = with pkgs; [
              pkg-config
              zig_0_17
              llvmPackages.libclang
            ];

            buildInputs =
              with pkgs;
              [
                libgit2
                openssl
              ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ libiconv ];

            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            preBuild = ''
              export HOME="$TMPDIR"
              export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-global-cache"
            '';
            dontUseZigConfigure = true;
            dontUseZigBuild = true;
            dontUseZigCheck = true;
            dontUseZigInstall = true;
            doCheck = false;
          };
      });

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/fff";
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages =
            with pkgs;
            [
              cargo
              rustc
              rustfmt
              clippy
              zig_0_17
              pkg-config
              openssl
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
              pkgs.libiconv
            ];

          LIBCLANG_PATH = pkgs.lib.makeLibraryPath (with pkgs; [ llvmPackages.libclang ]);
          PKG_CONFIG_PATH = pkgs.lib.makeSearchPathOutput "dev" "lib/pkgconfig" [
            pkgs.openssl
          ];
        };
      });

      checks = forAllSystems (pkgs: {
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      });
    };
}
