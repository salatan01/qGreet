{
  description = "qGreet: no-password swipe-up greeter for a direct Niri login (Rust)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f system);
      pkgsFor = system: import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      toolchainFor = pkgs: pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
    in
    {
      packages = forAll (system:
        let
          pkgs = pkgsFor system;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchainFor pkgs;
            rustc = toolchainFor pkgs;
          };
        in
        rec {
          qgreet = pkgs.callPackage ./nix/package.nix { inherit rustPlatform; };
          default = qgreet;
        });

      devShells = forAll (system:
        let
          pkgs = pkgsFor system;
          deps = import ./nix/deps.nix { inherit pkgs; };
        in
        {
          default = pkgs.mkShell {
            name = "qgreet-dev";

            nativeBuildInputs = [
              (toolchainFor pkgs)
              pkgs.pkg-config
              pkgs.rustPlatform.bindgenHook   # sets LIBCLANG_PATH / BINDGEN_EXTRA_CLANG_ARGS
              pkgs.mold                       # fast linker (opt-in via RUSTFLAGS)
            ];

            buildInputs = deps.buildLibs;

            packages = with pkgs; [
              # cargo tooling
              just cargo-nextest cargo-deny cargo-audit cargo-watch cargo-expand cargo-flamegraph
              # headless testing: compositor, screenshots, media, audio control
              # weston = negative case (no layer-shell, no seat); sway = CI fallback
              # wtype / wlrctl = input injection for the nested-niri tests (M3/M5)
              weston sway wtype wlrctl grim wayland-utils wev
              ffmpeg mpv imagemagick
              # VAAPI plugin for the Intel GPU. NixOS does not put it in
              # /run/opengl-driver/lib/dri unless the host enables it, so the
              # dev shell supplies one for diagnosis only (the packaged
              # renderer still searches the host's driver directory).
              intel-media-driver
              pipewire wireplumber            # wpctl for the volume path
              # the real compositor, for nested/manual runs (never as the dev machine's session)
              niri
              # debugging / profiling
              gdb valgrind strace ltrace perf
              # misc
              jq shellcheck nixpkgs-fmt nil systemd
            ];

            # dlopen'd libraries (EGL, wayland-egl, xkbcommon, vaapi...) must be findable at run time.
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath deps.runtimeLibs + ":/run/opengl-driver/lib";
            RUST_SRC_PATH = "${toolchainFor pkgs}/lib/rustlib/src/rust/library";

            shellHook = ''
              # libva only searches its built-in directory unless told otherwise.
              # Keep an explicit user value; otherwise search the dev plugin and
              # the host's NixOS graphics drivers.
              if [ -z "''${LIBVA_DRIVERS_PATH:-}" ]; then
                export LIBVA_DRIVERS_PATH="${pkgs.intel-media-driver}/lib/dri:/run/opengl-driver/lib/dri"
              fi
              echo "qgreet-rs devShell: $(rustc --version)"
              echo "  just check   fmt + clippy + nextest (the gate)"
              echo "  just shot    windowed render in nested niri -> shots/"
              echo "  Dev safety: QGREET_DRY_VOLUME=1 (see .envrc). 'just panic' kills a stuck overlay."
            '';
          };
        });

      nixosModules.default = import ./nix/module.nix self;

      checks = forAll (system: {
        package = self.packages.${system}.default;
      });

      formatter = forAll (system: (pkgsFor system).nixpkgs-fmt);
    };
}
