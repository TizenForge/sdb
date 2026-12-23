{
  description = "sdb: a client of the Samsung Debug Bridge for Samsung Tizen TVs";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;
    in
    {
      checks.${system}.default = pkgs.rustPlatform.buildRustPackage {
        name = "tizenforge-sdb-check";
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./rustfmt.toml
            ./crates
          ];
        };
        cargoLock.lockFile = ./Cargo.lock;
        nativeBuildInputs = [
          pkgs.clippy
          pkgs.rustfmt
        ];
        buildPhase = ''
          cargo fmt --all --check
          cargo clippy --offline --workspace --all-targets -- -D warnings
        '';
        checkPhase = "cargo test --offline --workspace";
        installPhase = "touch $out";
      };
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          pkgs.cargo
          pkgs.rustc
          pkgs.clippy
          pkgs.rustfmt
        ];
      };
      formatter.${system} = pkgs.nixfmt;
    };
}
