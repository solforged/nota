{
  description = "Nota: names, saved items, FSRS cards, and past sessions for one person and their agents";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      mkNota =
        pkgs:
        let
          inherit (pkgs) lib;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "nota";
          version = "0.2.0";
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          # nixpkgs cargo-setup-hook forces pkg-config globally; override so
          # rusqlite uses its bundled SQLite+FTS5 amalgamation consistently
          # across Linux and macOS targets.
          preBuild = ''
            export LIBSQLITE3_SYS_USE_PKG_CONFIG=0
          '';
          preCheck = ''
            export LIBSQLITE3_SYS_USE_PKG_CONFIG=0
          '';
          meta = {
            description = "Names, saved items, FSRS cards, and past sessions";
            license = lib.licenses.mit;
            mainProgram = "nota";
          };
        };
    in
    {
      packages = forAllSystems (pkgs: {
        default = mkNota pkgs;
        nota = mkNota pkgs;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.rustc
            pkgs.cargo
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
            pkgs.python3
          ];

          env.RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-tree);

      checks = forAllSystems (
        pkgs:
        let
          nota = mkNota pkgs;
        in
        {
          package = nota;

          conform = pkgs.runCommand "nota-conform" { nativeBuildInputs = [ pkgs.python3 ]; } ''
            export TZDIR=${pkgs.tzdata}/share/zoneinfo
            python3 ${./scripts/conform.py} ${nota}/bin/nota
            touch "$out"
          '';

          hermes = pkgs.runCommand "nota-hermes" { nativeBuildInputs = [ pkgs.python3 ]; } ''
            export TZDIR=${pkgs.tzdata}/share/zoneinfo
            python3 ${self}/scripts/conform_hermes.py ${nota}/bin/nota
            touch "$out"
          '';

          fmt = pkgs.runCommand "nota-fmt" { nativeBuildInputs = [ pkgs.rustfmt ]; } ''
            cd ${self}
            rustfmt --edition 2024 --check src/*.rs
            touch "$out"
          '';
        }
      );
    };
}
