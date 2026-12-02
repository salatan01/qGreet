# Decisions log

Newest last. Format: `YYYY-MM-DD  decision  (why)  [owner|agent]`.

2026-12-01  Rust only, no QML  (startup time, crash isolation, mpv decode)  [owner]
2026-12-01  Overlay under Niri (option A), not pre-compositor DRM  (robustness, simplicity)  [owner]
2026-12-01  Supervisor + renderer processes; libmpv + OpenGL (mpv render API is GL-only)  [owner approved]
2026-12-01  systemd user unit, not Niri spawn-at-startup  [owner approved]
2026-12-01  Config in ~/.config/qgreet/config.json, hot-reloaded; no control socket in v1  [owner]
2026-12-02  Instant-start poster (pre-picked next video + cached first frame) added to v0.3; optional, off switch `poster:false`  [owner asked]
2026-12-01  `volume` defaults to null; video change is a dip, not a crossfade; `repeat` unsupported  [call: owner may overrule]
