# Decisions log

Newest last. Format: `YYYY-MM-DD  decision  (why)  [owner|agent]`.

2026-12-01  Rust only, no QML  (startup time, crash isolation, mpv decode)  [owner]
2026-12-01  Overlay under Niri (option A), not pre-compositor DRM  (robustness, simplicity)  [owner]
2026-12-01  Supervisor + renderer processes; libmpv + OpenGL (mpv render API is GL-only)  [owner approved]
2026-12-01  systemd user unit, not Niri spawn-at-startup  [owner approved]
2026-12-01  Config in ~/.config/qgreet/config.json, hot-reloaded; no control socket in v1  [owner]
2026-12-02  Instant-start poster (pre-picked next video + cached first frame) added to v0.3; optional, off switch `poster:false`  [owner asked]
2026-12-01  `volume` defaults to null; video change is a dip, not a crossfade; `repeat` unsupported  [call: owner may overrule]
2026-12-02  Test rig: nested niri (`scripts/niri-nested.sh`) is the primary compositor for layer-shell/overlay/exclusive-keyboard/cursor tests; weston headless only for `--windowed` runs and as the "no layer-shell" negative case; sway headless (`scripts/headless.sh`) only as the no-display CI fallback  (M0 measured weston headless: no `zwlr_layer_shell_v1`, no `wl_seat`; nested niri 26.04 exports `zwlr_layer_shell_v1` v5, `wl_seat` with pointer/keyboard/touch, `zwp_virtual_keyboard_manager_v1`, `zwlr_virtual_pointer_manager_v1` v2 and `zwlr_screencopy_manager_v1` v3)  [owner directed]
2026-12-02  Input injection in the niri rig uses `wtype` (virtual keyboard) and `wlrctl` (virtual pointer); both verified against nested niri in M0 (text typed, Enter executed, pointer moved/clicked). A screenshot via `niri msg action screenshot-screen` also shows the compositor-drawn cursor, so the hidden-cursor test can be a screenshot assertion as well as `WAYLAND_DEBUG=1`  [agent, verified]
2026-12-02  Nested niri's output is the parent window's size (930x971 on this machine), not 1280x720; tests query the real `wl_output`/`niri msg outputs` size. `--size` on `scripts/niri-nested.sh` is accepted for CLI parity and ignored  [agent, evidence]
2026-12-02  `just check` runs nextest with `--no-tests=pass` for M0 only, because the M0 stubs contain no tests and nextest >= 0.9 exits 4 on "no tests to run"; remove the flag when M1 adds the first tests  [agent]
2026-12-02  `flake.nix`: replaced deprecated `linuxPackages.perf` with `perf` (evaluation warning); added `sway` (CI fallback compositor) and `wtype`/`wlrctl` (input injection for the nested-niri rig)  [agent]
2026-12-02  `deny.toml`: added `allow-wildcard-paths = true` (workspace-internal `{ workspace = true }` path deps are not registry wildcards) and allowed `BSL-1.0` (`xxhash-rust`, pulled in by `notify`; OSI-approved and FSF-free)  [agent]
