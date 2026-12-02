# Single source of truth for native dependencies, used by the devShell and the package.
{ pkgs }:
let
  inherit (pkgs) lib;
in
rec {
  # needed at build time (headers, pkg-config files)
  buildLibs = with pkgs; [
    wayland
    wayland-protocols
    libxkbcommon
    libglvnd          # libEGL / libGL dispatch
    mesa              # software rasteriser (llvmpipe) for headless tests
    mpv-unwrapped     # libmpv
    ffmpeg
    libva
    libvdpau
    pipewire
    fontconfig
    freetype
    libdrm
  ];

  # needed at run time via dlopen / dynamic linking; the package wrapper prefixes these.
  # /run/opengl-driver/lib (the real GPU driver on NixOS) is appended by the wrapper.
  runtimeLibs = with pkgs; [
    wayland
    libxkbcommon
    libglvnd
    mpv-unwrapped
    ffmpeg
    libva
    libvdpau
    pipewire
    fontconfig
    freetype
    libdrm
  ];

  runtimeBins = with pkgs; [ wireplumber ];   # wpctl, used by qgreetd for the startup volume
}
