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
    lib = nixpkgs.lib;
    linuxSystems = lib.filter (lib.hasSuffix "-linux") lib.systems.flakeExposed;
    forEachSystem = lib.genAttrs linuxSystems;
    ciSystems = [
      "x86_64-linux"
      "aarch64-linux"
    ];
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
          pkgs.cargo
        ];
        buildInputs = libs;
        LD_LIBRARY_PATH = lib.makeLibraryPath libs;
      };
    });

    githubActions = nix-github-actions.lib.mkGithubMatrix {
      checks = lib.genAttrs ciSystems (system: {
        inherit (self.packages.${system}) hijacker;
      });
    };
  };
}
