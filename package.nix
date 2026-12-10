{ lib, rustPlatform, sqlite }:

rustPlatform.buildRustPackage {
  pname = "opencode-proxy";
  version = "0.1.0";

  src = lib.cleanSource ./.;

  cargoLock.lockFile = ./Cargo.lock;

  buildInputs = [ sqlite ];

  meta = {
    description = "One OpenCode service endpoint that fans out to a sandboxed backend per workspace";
    license = lib.licenses.mit;
    mainProgram = "opencode-proxy";
    platforms = lib.platforms.linux;
  };
}
