{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;

      # The release targets.
      forAllSystems = lib.genAttrs [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];

      # The release's CalVer, `<YYYY-MM-DD-HHMM>+<short rev>`, stamped from
      # the commit instead of the clock. build.rs would fall back to jj,
      # which the build sandbox doesn't have.
      version =
        let
          date = self.lastModifiedDate;
          part = start: len: builtins.substring start len date;
          rev = self.shortRev or self.dirtyShortRev or "unknown";
        in
        "${part 0 4}-${part 4 2}-${part 6 2}-${part 8 4}+${rev}";
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "ramekin";
            inherit version;

            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./build.rs
                ./src
                ./assets
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;

            env.RAMEKIN_VERSION = version;

            meta = {
              description = "Containerized harness for running coding agents";
              homepage = "https://github.com/kejadlen/ramekin";
              mainProgram = "ramekin";
            };
          };
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${system}.default ];
            packages = with pkgs; [
              clippy
              rust-analyzer
              rustfmt
              just
              jujutsu
            ];
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          };
        }
      );

      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
