# qGreet (v0.3, Rust)

A no-password, swipe-up greeter for a direct Niri login on NixOS: looping video background,
frosted-glass clock box, fail-open crash policy.

There is no password and no authentication: the greeter is a curtain you swipe away (or press
Enter/Space/Up through) at login. It is not a lock screen.

## Install (NixOS)

Add the flake as an input and enable the module. `services.qgreet` installs the package,
sets up tty1 autologin into `niri-session`, and defines the systemd user unit that
`niri.service` starts.

```nix
{
  inputs.qgreet = {
    url = "github:salatan01/qgreet";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  # in your configuration:
  services.qgreet = {
    enable = true;
    autologin.user = "<your user>";
    settings = {
      videoDirectory = "~/qSets/qGreet";
      volume = 20;                         # optional; omit to never touch the volume
    };
  };
  programs.niri.enable = true;             # required (asserted)
}
```

`inputs.nixpkgs.follows = "nixpkgs"` builds qGreet against your system's nixpkgs instead of
a second copy; `flake.lock` pins the exact revision.

The greeter runs as a systemd **user** service (`qgreet.service`, `Type=notify`), started
as soon as niri is up.

`nix build .#default` builds the package on its own; `result/bin/qgreetd` starts the
supervisor and its sibling `qgreet-render`.

## Config

`docs/CONFIG.md` is the full key list. Layering, later wins:

1. `/etc/qgreet/config.json` — system defaults written by the module (`services.qgreet.settings`)
2. `~/.config/qgreet/config.json` — the user file (source of truth)
3. `$QGREET_CONFIG` — development/tests

A minimal user file:

```json
{
  "videoDirectory": ["~/qSets/qGreet", "/mnt/media/loops"],
  "mode": "random",
  "playback": 2,
  "volume": 20
}
```

`volume: null` (the default) never touches the volume or mute state. All keys hot-reload.

## Launch

tty1 autologin execs `niri-session`; `niri.service` pulls in `qgreet.service`
(`Requisite=`/`After=niri.service`, `WantedBy=niri.service`). `qgreetd` sends `READY=1` at
the first presented frame (or after 5 s), so the greeter is on screen before the desktop.
Start your bar/desktop after it, in `~/.config/niri/config.kdl`:

```kdl
spawn-at-startup "sh" "-c" "systemctl --user start qgreet.service; exec <your command>"

layout {
    background-color "#000000" // match qGreet's first (black) frame; no green flash
}
```

A crash restarts the greeter; unlock (or any fail-open exit 0) does not. See
`docs/ARCHITECTURE.md` sections 3, 3a and 3b.

## Recovery

If the greeter ever grabs the screen:

1. Switch to a text console: **Ctrl+Alt+F2**, log in.
2. `systemctl --user stop qgreet` (stops the unit and its children).
3. If it is not a unit (a stray dev run): `pkill -f qgreet-render; pkill -f qgreetd`.

No videos showing? Point `videoDirectory` at a folder that exists in
`~/.config/qgreet/config.json`, then `systemctl --user restart qgreet`. Fail-open means a
missing folder, a broken config or a missing layer-shell never keeps you off the desktop.

## Development

`nix develop` (or `direnv allow`), then `just check` (fmt + clippy + tests) — it must be
green before and after every change. Read `AGENTS.md` -> `PLAN.md` -> `docs/ARCHITECTURE.md`
-> `docs/CONFIG.md` -> `docs/PROTOCOL.md`. `reference/v0.2-core/` is porting material from
the abandoned Quickshell/QML build; it is not part of the workspace.
