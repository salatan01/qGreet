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

      checks = forAll (system:
        let
          pkgs = pkgsFor system;
          # ExecStart must resolve for `systemd-analyze verify`, so the module gets a
          # stub package and the stub is an input of the check (mounted in the sandbox).
          stubPackage = pkgs.writeShellScriptBin "qgreetd" "exit 0";
          nixos = nixpkgs.lib.nixosSystem {
            inherit system;
            modules = [
              self.nixosModules.default
              {
                services.qgreet = {
                  enable = true;
                  autologin.user = "tester";
                  package = stubPackage;
                };
                users.users.tester.isNormalUser = true;
                programs.niri.enable = true;
              }
            ];
          };
        in
        {
          package = self.packages.${system}.default;
          # The module must evaluate, the generated user unit must carry the M7 keys,
          # and systemd must accept it. (Full boot is the owner's [U] step.)
          module = pkgs.runCommand "qgreet-module-check"
            {
              nativeBuildInputs = [ pkgs.systemd stubPackage ];
              qgreetUnit = pkgs.writeText "qgreet.service" nixos.config.systemd.user.units."qgreet.service".text;
              # The tty1 hook must use niri-session -l, so its login-shell re-exec
              # does not re-source /etc/profile and loop back into the hook.
              autologinProfile = pkgs.writeText "profile" nixos.config.environment.etc.profile.text;
            } ''
            mkdir -p units
            cp "$qgreetUnit" units/qgreet.service

            # The tty1 login hook uses niri-session -l so its login-shell re-exec
            # skips another shell round instead of recursively re-sourcing the hook.
            grep -Eq 'exec niri-session -l' "$autologinProfile"

            # The generated unit must carry the M7 launch contract.
            grep -q 'Requisite=niri.service'      units/qgreet.service
            grep -q 'After=niri.service'          units/qgreet.service
            grep -q 'WantedBy=niri.service'       units/qgreet.service
            grep -q 'Type=notify'                 units/qgreet.service
            grep -q 'NotifyAccess=main'           units/qgreet.service
            grep -q 'Restart=on-failure'          units/qgreet.service
            grep -q 'RestartPreventExitStatus=0'  units/qgreet.service
            grep -q 'StartLimitIntervalSec=60'    units/qgreet.service
            grep -q 'StartLimitBurst=3'           units/qgreet.service
            grep -q 'TimeoutStartSec=15s'         units/qgreet.service
            # Fail open: no dev-only variable may leak from the module either.
            if grep -Eq 'QGREET_DRY_VOLUME|QGREET_WPCTL|QGREET_CONFIG|QGREET_WINDOWED|QGREET_FRAME_STATS|LIBGL_ALWAYS_SOFTWARE' \
                 units/qgreet.service; then
              echo "dev-only variables leaked into the generated qgreet.service" >&2
              exit 1
            fi

            # systemd must accept the unit. `--user` keeps the temporary manager's
            # runtime directory writable ($XDG_RUNTIME_DIR) instead of /run/systemd,
            # which is read-only in the sandbox; `--recursive-errors=no` ignores the
            # dependencies (niri/pipewire/wireplumber are not real user units here),
            # so only the qgreet unit itself is judged.
            export XDG_RUNTIME_DIR="$PWD/rt"
            mkdir -p "$XDG_RUNTIME_DIR"
            systemd-analyze --user verify --recursive-errors=no --man=no units/qgreet.service
            echo "qgreet.service: verified by systemd-analyze"
            touch $out
          '';
        });

      formatter = forAll (system: (pkgsFor system).nixpkgs-fmt);
    };
}
