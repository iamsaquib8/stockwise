{
  description = "StockWise: stock market toolkit for your terminal (Indian NSE/BSE and US stocks)";

  # nix run github:iamsaquib8/stockwise -- quote RELIANCE TCS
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
              ./crates
              ./src
              # Built-in backtest strategies, embedded with include_str!.
              ./examples/strategies
              # The `serve` web dashboard, embedded with include_str!.
              ./web
              # The scoring methodology the MCP server serves, embedded with include_str!.
              ./docs/methodology.md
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
