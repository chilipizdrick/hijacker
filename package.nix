{
  lib,
  pipewire,
  pkg-config,
  rustPlatform,
  ...
}:
rustPlatform.buildRustPackage {
  pname = "hijacker";
  version = "0.3.3";

  src = lib.cleanSource ./.;
  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook
  ];

  buildInputs = [
    pipewire
  ];

  cargoTestFlags = [ "--workspace" ];

  meta = {
    mainProgram = "hijacker";
    platforms = lib.platforms.linux;
  };
}
