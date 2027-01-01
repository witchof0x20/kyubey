{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay.url = "github:oxalica/rust-overlay";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay, crane }:
    flake-utils.lib.eachDefaultSystem
      (system:
        let
          pkgs = (import nixpkgs) {
            inherit system;
            overlays = [ (import rust-overlay) ];
          };
          rust_toolchain =
            p: pkgs.rust-bin.stable.latest;
          craneLib = (crane.mkLib pkgs).overrideToolchain (p: (rust_toolchain p).minimal);
        in
        {
          packages.default = craneLib.buildPackage {
            src = craneLib.cleanCargoSource ./.;
            strictDeps = true;
            # For the tests.
            nativeBuildInputs = [ pkgs.openssh ];
            meta = {
              mainProgram = "kyubey";
              license = pkgs.lib.licenses.gpl3Only;
            };
          };

          checks = {
            package = self.packages.${system}.default;
            hm-module = import ./nix/hm-module-check.nix { inherit self pkgs; };
          };

          devShells.default = pkgs.mkShell {
            nativeBuildInputs = [
              ((rust_toolchain pkgs).default.override {
                extensions = [ "rust-src" "rustfmt" "rust-analyzer" "clippy" ];
              })
            ];
          };
        }
      ) // {
      homeManagerModules.default = import ./nix/hm-module.nix self;
    };
}
