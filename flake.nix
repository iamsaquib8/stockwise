{
  description = "StockWise: pure-Rust algorithmic trading engine, local market-data vault, live terminal & MCP server";

  # nix run github:iamsaquib8/stockwise -- watch binance:BTCUSDT
  # nix profile install github:iamsaquib8/stockwise
  # nix develop          # shell with cargo, clippy, rustfmt and rust-analyzer

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      manifest = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      crate = manifest.package;
      wsPkg = manifest.workspace.package;
    in
    {
      packages = forAllSystems (pkgs: {
        stockwise = pkgs.rustPlatform.buildRustPackage {
          pname = crate.name;
          inherit (wsPkg) version;

          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              # A test compares the report's disclaimer with it.
              ./DISCLAIMER.md
              ./crates
              ./src
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;

          meta = {
            inherit (crate) description;
            inherit (wsPkg) homepage;
            changelog = "https://github.com/iamsaquib8/stockwise/blob/main/CHANGELOG.md";
            license = pkgs.lib.licenses.mit;
            mainProgram = "stockwise";
            platforms = systems;
          };
        };
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.stockwise;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.stockwise ];
          packages = with pkgs; [
            clippy
            rustfmt
            rust-analyzer
          ];
        };
      });

      # `nix flake check` builds the package, which runs `cargo test`.
      checks = forAllSystems (pkgs: {
        stockwise = self.packages.${pkgs.stdenv.hostPlatform.system}.stockwise;
      });
    };
}
