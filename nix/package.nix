{ lib, pkgs, rustPlatform, pkg-config, makeWrapper }:
let
  deps = import ./deps.nix { inherit pkgs; };
in
rustPlatform.buildRustPackage {
  pname = "qgreet";
  version = "0.3.0";

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../rustfmt.toml
      ../clippy.toml
      ../crates
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [ pkg-config makeWrapper rustPlatform.bindgenHook ];
  buildInputs = deps.buildLibs;

  # the test double is not shipped
  cargoBuildFlags = [ "--workspace" "--exclude" "qgreet-fake-render" ];
  doCheck = true;
  cargoTestFlags = [ "--workspace" "--exclude" "qgreet-render" ];   # renderer needs a compositor; tested via scripts/headless.sh

  postInstall = ''
    wrapProgram $out/bin/qgreet-render \
      --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath deps.runtimeLibs}:/run/opengl-driver/lib
    wrapProgram $out/bin/qgreetd \
      --set-default QGREET_RENDER $out/bin/qgreet-render \
      --prefix PATH : ${lib.makeBinPath deps.runtimeBins}
  '';

  meta = {
    description = "No-password swipe-up greeter with video background for a direct Niri login";
    mainProgram = "qgreetd";
    platforms = lib.platforms.linux;
  };
}
