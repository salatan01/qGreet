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

  # The qgreetd integration tests need the test double at check time, so the whole
  # workspace is built; the double is removed from the output below (not shipped).
  cargoBuildFlags = [ "--workspace" ];
  doCheck = true;
  cargoTestFlags = [ "--workspace" "--exclude" "qgreet-render" ];   # renderer needs a compositor; tested via scripts/headless.sh

  postInstall = ''
    # the test double is not shipped
    rm -f $out/bin/qgreet-fake-render
    # libva otherwise only looks in its compiled-in directory. NixOS puts the
    # host's VAAPI driver in /run/opengl-driver/lib/dri (the owner installs
    # intel-media-driver there); --set-default preserves an explicit override.
    wrapProgram $out/bin/qgreet-render \
      --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath deps.runtimeLibs}:/run/opengl-driver/lib \
      --set-default LIBVA_DRIVERS_PATH /run/opengl-driver/lib/dri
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
