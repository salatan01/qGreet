# Changelog

## 0.3.0

First release of the Rust v0.3 line: a no-password, swipe-up greeter for a direct Niri login
on NixOS (no display manager, no password, no authentication).

### Features

- **Video background.** One loopless video at a time from one or more folders, chosen with a
  shuffle bag so nothing repeats before everything has played; normal changes crossfade
  (200 ms), the first video uses the entrance dip. `mode`: random / sequential / fixed.
- **Frosted-glass card.** Clock, date, optional name and video title over a dual-Kawase blur;
  `blur: false` falls back to a tinted card. Text shaped at the output's physical size.
- **Unlock.** Swipe up past a threshold, or Enter / KP_Enter / Space / Up. The cursor is never
  visible. No password, no PAM.
- **Outputs.** `monitors`: all / primary / a list of names; fractional scale and HiDPI via
  `wp_fractional_scale_v1` + `wp_viewporter`, integer scale fallback.
- **Audio.** Optional volume set at launch (`volume`, read back and never louder) and an audio
  gate so the video is silent until it is on screen; both mpv slots open the real output.
- **Fail open.** A supervisor + renderer pair; a renderer crash is restarted (bounded), a
  clean exit 0 (unlock, no video folder, no layer-shell) is never restarted. A broken config
  cannot crash the greeter.
- **Config.** `/etc/qgreet/config.json` -> `~/.config/qgreet/config.json` -> `$QGREET_CONFIG`,
  merged per key and hot-reloaded. See `docs/CONFIG.md`.
- **Packaging.** `nix build` produces a wrapped `qgreetd`/`qgreet-render` (libmpv/ffmpeg
  bundled; GL and VAAPI resolve from the host's `/run/opengl-driver/lib`). A NixOS module
  `services.qgreet` sets tty1 autologin into `niri-session`, writes system config defaults,
  and defines the `Type=notify` user unit that `niri.service` starts.

### Performance

The startup critical path presents one clean solid dark frame first, primes the first video
before the supervisor's `play` and shapes the card text off the render thread. The section 7
targets (first frame <= 150 ms, first video <= 300 ms) were measured on the headless rig in
`docs/PERF.md`; the first-frame target measured 163–164 ms and the first-video target was not
reliably demonstrated there. The owner's hardware measurement is still pending
(`docs/VERIFY-ON-HARDWARE.md`, M7 and the `[U]` list).

### Still to verify on the owner's machine

Not blockers for the code, but **not yet confirmed** (see `docs/VERIFY-ON-HARDWARE.md`, M7
and the `[U]` list): the real tty1 autologin boot and niri ordering; the "no green flash"
first-frame match; volume 20 % and audio on every play on the real unit; the smoothness/look
gates; and the section 7 startup targets, which are still missed on the headless rig.
