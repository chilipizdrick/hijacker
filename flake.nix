{
  description = "minimal flake template";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nix-github-actions = {
      url = "github:nix-community/nix-github-actions";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    nix-github-actions,
    ...
  }: let
    forEachSystem = nixpkgs.lib.genAttrs nixpkgs.lib.systems.flakeExposed;
  in {
    packages = forEachSystem (system: let
      pkgs = nixpkgs.legacyPackages.${system};
    in rec {
      hijacker = pkgs.callPackage ./package.nix {};
      default = hijacker;
    });

    devShells = forEachSystem (system: let
      pkgs = nixpkgs.legacyPackages.${system};
      libs = [
        pkgs.clang-tools
        pkgs.pipewire
      ];
    in {
      default = pkgs.mkShell.override {stdenv = pkgs.llvmPackages.stdenv;} {
        nativeBuildInputs = [
          pkgs.pkg-config
          # pkgs.rustc
          # pkgs.cargo
          # pkgs.rustfmt
          # pkgs.clippy
          # pkgs.rust-analyzer
        ];
        buildInputs = libs;
        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath libs;
      };
    });

    githubActions = nix-github-actions.lib.mkGithubMatrix {checks = self.packages;};
  };
}
