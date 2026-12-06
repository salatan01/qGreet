# qGreet M7 (Packaging and Real Boot) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make `nix build` produce a working, correctly wrapped `qgreetd`/`qgreet-render`, make the NixOS module `services.qgreet` wire autologin -> niri-session -> the greeter with a fail-open restart policy, prove the launch/notify contract in the sandbox, document recovery, and hand the owner exact `[U]` boot steps.

**Architecture:** The greeter is a systemd **user** service `qgreet.service` (`Type=notify`, `Requisite=`/`After=`/`WantedBy=niri.service`) started by `niri-session`. `Requisite` (owner amendment) means a manual start while niri is inactive fails cleanly instead of pulling up a second compositor, and qgreet stops when niri stops. `qgreetd` sends `READY=1` at the first presented frame, or after 5 s, so a blocking `systemctl --user start` never deadlocks. The renderer is a layer-shell `overlay` on every output with exclusive keyboard interactivity; its first committed frame is a pure-black clear (`#000000`), which niri's `layout { background-color }` is set to match so there is no visible change before the first frame. A NixOS module renders system defaults to `/etc/qgreet/config.json` (layered under `~/.config/qgreet/config.json`), installs the package, sets tty1 autologin, and defines the unit with a restart policy that never restarts a clean fail-open exit 0.

**Tech Stack:** Rust 2024 (workspace crates `qgreet-proto`, `qgreet-core`, `qgreetd`, `qgreet-render`, `qgreet-fake-render`); Nix flakes, `rustPlatform.buildRustPackage`, `makeWrapper`, NixOS systemd module; systemd 262 user manager; niri 26.04.

**Spec:** owner launch design (this task); binds to `docs/ARCHITECTURE.md` sections 2/3/6/8, `docs/CONFIG.md`, `docs/PROTOCOL.md`, `PLAN.md` M7.

## Global Constraints

- Fail open: no code path may leave the user without a desktop; when in doubt exit 0. (AGENTS.md)
- `qgreetd`, `qgreet-core`, `qgreet-proto`: `#![forbid(unsafe_code)]`; no `unwrap`/`expect`/`panic!`/`todo!()` outside tests; no graphics/media crates in their dependency tree. (AGENTS.md)
- The package and the module must **not** set dev-only variables (`QGREET_DRY_VOLUME`, `QGREET_WPCTL`, `QGREET_CONFIG`, `QGREET_WINDOWED`, `QGREET_FRAME_STATS`, `LIBGL_ALWAYS_SOFTWARE`). These come only from `.envrc`/`dev/` at development time.
- `just check` (fmt-check + clippy `-D warnings` + nextest) must be green at the start and end of every task; never leave the tree red.
- Config/protocol changes require a doc change in the same commit (none expected in M7).
- Work only on M7. Do not start M8 (Task 8 below prepares the M8 README/CHANGELOG/tag but stops there).
- Never touch the owner's real units/config or enable autologin; that is a `[U]` step for the owner. Never run the renderer as a layer-shell overlay on the real session.
- Every Nix user-unit behaviour claim is backed by a real `systemctl --user` probe on this host (systemd 262, user manager present at `/run/user/1000`).

## Review Focus

Failure modes the spec implies that a naive M7 could ship broken; each is pinned by a test in the task named.

1. **Restart-on-fail-open.** `Type=notify` treats "exit 0 before `READY=1`" as a failed start, so `Restart=on-failure` restarts a clean fail-open greeter (verified: 3 restarts then `start-limit-hit`). Expected: exit 0 is never restarted, a crash still is. -> Task 2 (`RestartPreventExitStatus=0`) + Task 3.
2. **Blocking start deadlock.** If `qgreetd` dies before `READY=1`, a blocking `systemctl --user start` must return, not hang. Expected: returns as soon as the process exits. -> Task 3.
3. **Wrapper clobbers a user's `LIBVA_DRIVERS_PATH`.** Expected: `--set-default` (preserve an explicit value). -> Task 1.
4. **Dev-only variables leaking into the package.** Expected: none present in the wrapped binaries or the module. -> Task 1.
5. **Autologin for the wrong tty/user, or the unit started without `WAYLAND_DISPLAY`.** Expected: only tty1 for the configured user, and the unit ordered after `niri.service`. -> Task 2 (assertions) + Task 6 (`[U]`).

---

## File Structure

- `nix/package.nix` — modify: guarantee the wrappers (`LD_LIBRARY_PATH`, `QGREET_RENDER`, `wpctl` on PATH, `LIBVA_DRIVERS_PATH` via `--set-default`) and no dev vars.
- `nix/module.nix` — modify: `Requires`/`RestartPreventExitStatus`, assertions, keep autologin + `/etc/qgreet/config.json`.
- `flake.nix` — modify: `checks.package`, `checks.module` (evaluation + `systemd-analyze verify`), optional `checks.vm`.
- `tests/package-check.sh` — create: assertions on `result/`.
- `tests/m7-launch.sh` — create: real transient-unit probes of the launch/notify contract.
- `tests/recovery.sh` — create: the documented recovery recipe against decoy processes.
- `justfile` — modify: `launch-check`, `recovery-check`, `nix-package-check`.
- `docs/VERIFY-ON-HARDWARE.md` — modify: new `## M7` owner section.
- `docs/DECISIONS.md` — modify: M7 entries.
- `docs/ARCHITECTURE.md` — modify: section 3 launch details; section 5 first-frame color.
- `docs/FAILURES.md` — modify: recovery rows; `nix/module.nix` reference for the restart policy.
- `PLAN.md` — modify: tick M7 `[S]` boxes with evidence.
- `README.md` — rewrite (M8 prep): install, config, launch, recovery.
- `CHANGELOG.md` — create (M8 prep): 0.3.0.

---

### Task 1: Package builds and is wrapped correctly

**Files:**
- Modify: `nix/package.nix`
- Create: `tests/package-check.sh`
- Modify: `justfile` (add `nix-package-check`)
- Modify: `flake.nix` (add `checks.package` in Task 7; here just run `nix build`)

**Interfaces:**
- Produces: `result/bin/qgreetd`, `result/bin/qgreet-render`; env `QGREET_RENDER` in the `qgreetd` wrapper; `wpctl` on the wrapper PATH; `LIBVA_DRIVERS_PATH` default in the `qgreet-render` wrapper. Task 7's `checks.package` consumes `self.packages.${system}.default`.

- [ ] **Step 1: Confirm the package evaluates; build it.**

Run: `nix build .#default 2>&1 | tail -20`
Expected: succeeds; `result/bin/qgreetd` and `result/bin/qgreet-render` exist. If the build fails on a crate/API, fix the smallest thing and record it in `docs/DECISIONS.md`.

- [ ] **Step 2: Verify the wrappers by hand (the values the test will assert).**

```bash
head -40 result/bin/qgreetd | grep -E 'QGREET_RENDER|PATH'
head -40 result/bin/qgreet-render | grep -E 'LD_LIBRARY_PATH|LIBVA_DRIVERS_PATH'
result/bin/qgreetd --help 2>&1 | head -1 || true   # do NOT run qgreet-render --help (hangs)
```
Expected: `qgreetd` sets `QGREET_RENDER` to its sibling and prefixes `PATH` with a `wireplumber` bin dir; `qgreet-render` prefixes `LD_LIBRARY_PATH` with the runtime libs plus `/run/opengl-driver/lib` and sets `LIBVA_DRIVERS_PATH` **only if unset** (makeWrapper renders this as `: "${LIBVA_DRIVERS_PATH:=/run/opengl-driver/lib/dri}"`).

- [ ] **Step 3: Write the failing test `tests/package-check.sh`.**

It checks presence, the wrapper env, the guarded `LIBVA_DRIVERS_PATH` default, and the absence of dev-only variables. Never runs the renderer.

```bash
#!/usr/bin/env bash
# Asserts the built package is present and wrapped as M7 requires.
set -euo pipefail
root="${1:-result}"
fail() { echo "FAIL: $*" >&2; exit 1; }
[ -x "$root/bin/qgreetd" ]       || fail "no $root/bin/qgreetd"
[ -x "$root/bin/qgreet-render" ] || fail "no $root/bin/qgreet-render"
grep -q 'QGREET_RENDER'          "$root/bin/qgreetd"       || fail "qgreetd does not set QGREET_RENDER"
grep -q 'wireplumber'            "$root/bin/qgreetd"       || fail "qgreetd PATH has no wireplumber (wpctl)"
grep -q 'LD_LIBRARY_PATH'        "$root/bin/qgreet-render" || fail "qgreet-render has no LD_LIBRARY_PATH"
grep -q '/run/opengl-driver/lib' "$root/bin/qgreet-render" || fail "qgreet-render has no host driver dir"
grep -q 'LIBVA_DRIVERS_PATH'     "$root/bin/qgreet-render" || fail "qgreet-render has no LIBVA default"
# --set-default must guard the assignment so an explicit override is preserved.
grep -q 'LIBVA_DRIVERS_PATH:='   "$root/bin/qgreet-render" || fail "LIBVA default is not guarded (--set-default)"
# Dev-only variables must never be baked into the package.
if grep -RE 'QGREET_DRY_VOLUME|QGREET_WPCTL|QGREET_CONFIG|QGREET_WINDOWED|QGREET_FRAME_STATS' "$root/bin"; then
  fail "dev-only variables leaked into the package"
fi
echo "PASS: package is present and wrapped"
```

  If `makeWrapper` renders the guard differently from `LIBVA_DRIVERS_PATH:=`, replace the grep with the exact string from `head -40 result/bin/qgreet-render`; the assertion is "explicit override preserved", not a particular spelling.

- [ ] **Step 4: Run it.**

Run: `bash -n tests/package-check.sh && tests/package-check.sh result`
Expected: PASS.

- [ ] **Step 5: Add the `just` recipe and run the gate.**

```make
# M7: the built package exists and its wrappers carry the right env
nix-package-check:
    nix build .#default
    tests/package-check.sh result
```

Run: `just nix-package-check` -> PASS; `just check` -> green.

- [ ] **Step 6: Commit.**

```bash
git add nix/package.nix tests/package-check.sh justfile
git commit -m "build(nix): assert the packaged greeter exists and is wrapped (M7)"
```

---

### Task 2: NixOS module restarts correctly and asserts its inputs

**Files:**
- Modify: `nix/module.nix`
- Modify: `flake.nix` (the module-eval check is Task 7; here a standalone eval)

**Interfaces:**
- Consumes: `services.qgreet.package` (Task 1).
- Produces: user unit `qgreet.service` text with `Type=notify`, `NotifyAccess=main`, `Wants=`/`After=`/`Requisite=niri.service`, `WantedBy=niri.service`, `Restart=on-failure`, `RestartPreventExitStatus=0`, `RestartSec=300ms`, `StartLimitIntervalSec=60`, `StartLimitBurst=3`, `TimeoutStartSec=15s`. Task 3 and Task 7 read this text.

- [ ] **Step 1: Capture the current generated unit (the "before").**

Run the eval from the checkpoint (nixpkgs outPath is the flake's `inputs.nixpkgs`):
```bash
nix eval --impure --raw --expr '
let f = builtins.getFlake (toString ./.); n = f.inputs.nixpkgs; s = "x86_64-linux";
    c = n.lib.nixosSystem { system = s; modules = [ f.nixosModules.default
      { services.qgreet.enable = true; services.qgreet.autologin.user = "tester"; programs.niri.enable = true; } ]; };
in c.config.systemd.user.units."qgreet.service".text'
```
Expected: text with `WantedBy=niri.service`, `Type=notify`, but **no** `Requires=` and **no** `RestartPreventExitStatus=`.

- [ ] **Step 2: Implement the module changes in `nix/module.nix`.**

In `systemd.user.services.qgreet` add `requisite = [ "niri.service" ];` and in `serviceConfig` add `RestartPreventExitStatus = 0;`. Keep `after`, `wants`, `wantedBy = [ "niri.service" ]`, `Type`, `NotifyAccess`, `TimeoutStartSec = "15s"`, `Restart = "on-failure"`, `RestartSec = "300ms"`, `KillMode = "control-group"`, `Slice = "session.slice"`, and the `StartLimit*` unit config.

Add assertions (in `config.assertions`, beside the existing `programs.niri.enable` one):
```nix
{
  assertion = !cfg.autologin.enable || cfg.autologin.user != "";
  message = "services.qgreet.autologin.user must be set when autologin is enabled";
}
{
  assertion = !cfg.autologin.enable || (config.users.users ? ${cfg.autologin.user});
  message = "services.qgreet.autologin.user must name a defined user";
}
```
  (The second replaces the plan's original `volume` guard, which was unsound: `settings` is freeform JSON so a numeric comparison there can misfire. The user-exists check catches the real footgun of an autologin for a user that does not exist.)

- [ ] **Step 3: Verify the generated unit now carries the new keys.**

Run the Step 1 eval again.
Expected: `Requisite=niri.service` and `RestartPreventExitStatus=0` are present.

- [ ] **Step 4: `systemd-analyze verify` the unit.**

```bash
d=$(mktemp -d); for u in niri pipewire wireplumber; do
  printf '[Unit]\nDescription=%s stub\n\n[Service]\nType=simple\nExecStart=/bin/true\n' "$u" > "$d/$u.service"; done
nix eval --impure --raw --expr '<the Step 1 expression>' > "$d/qgreet.service"
SYSTEMD_UNIT_PATH="$d" systemd-analyze verify "$d/qgreet.service"; echo "rc=$?"
```
Expected: `rc=0` (verified working: valid dependency stubs are required because the real units are not in the verify path).

- [ ] **Step 5: Confirm the dev shell stays green.**

Run: `just check` -> green.

- [ ] **Step 6: Commit.**

```bash
git add nix/module.nix
git commit -m "feat(nix): fail-open restart policy and assertions for services.qgreet (M7)"
```

---

### Task 3: Launch / notify contract test

**Files:**
- Create: `tests/m7-launch.sh`
- Modify: `justfile` (add `launch-check`)

**Interfaces:**
- Consumes: the unit shape from Task 2.
- Produces: a sandbox proof of the six `[U]`-relevant systemd behaviours (four notify/restart, two `Requisite`). The owner's real boot (Task 6) is the authority; this is the stated substitute for a full VM boot.

- [ ] **Step 1: Write `tests/m7-launch.sh` with the six probes.**

It uses transient user units (`systemd-run --user --service-type=notify --property=NotifyAccess=all`) to exercise the exact semantics, on a timeout so it can never hang:

```bash
#!/usr/bin/env bash
# M7 launch contract, exercised against the real systemd user manager with
# transient units (nothing persistent is written; every unit is stopped in a trap).
# Requires a user systemd session; skips (exit 0) when there is none.
set -euo pipefail
systemctl --user is-system-running >/dev/null 2>&1 || { echo "SKIP: no user systemd session"; exit 0; }
fail() { echo "FAIL: $*" >&2; exit 1; }
units=(qgreet-probe-ready qgreet-probe-exit0 qgreet-probe-crash qgreet-probe-unlock)
cleanup() { for u in "${units[@]}"; do systemctl --user stop "$u" >/dev/null 2>&1; systemctl --user reset-failed "$u" >/dev/null 2>&1; done; }
trap cleanup EXIT

run() { # unit extra-props... -- command
  local unit="$1"; shift
  timeout 20 systemd-run --user --service-type=notify --property=NotifyAccess=all \
    --property=Restart=on-failure --property=RestartPreventExitStatus=0 \
    --property=RestartSec=0.3 --property=StartLimitIntervalSec=60 --property=StartLimitBurst=3 \
    "$@" --unit="$unit" 2>&1
}

# 1. A blocking start waits for READY=1, and returns as soon as it is sent.
start=$(date +%s.%N)
run qgreet-probe-ready bash -c 'sleep 3; systemd-notify --ready; sleep 60' >/dev/null
end=$(date +%s.%N); el=$(awk -v a=$start -v b=$end 'BEGIN{printf "%.1f", b-a}')
[ "$(systemctl --user is-active qgreet-probe-ready)" = active ] || fail "probe-ready not active"
awk -v e="$el" 'BEGIN{exit !(e>=2.5 && e<=6)}' || fail "start returned at ${el}s, not at READY (~3s)"
echo "  ready: blocking start returned at ${el}s (process lives 60s) -> READY waited for"

# 2. Dying before READY returns promptly (no deadlock); exit 0 is not restarted.
run qgreet-probe-exit0 bash -c 'sleep 1; exit 0' >/dev/null || true
sleep 2
n=$(systemctl --user show -p NRestarts --value qgreet-probe-exit0 2>/dev/null || echo 0)
[ "${n:-0}" = 0 ] || fail "exit 0 before READY was restarted ($n times)"
echo "  exit0: start returned, NRestarts=0 (RestartPreventExitStatus=0 holds)"

# 3. A crash (non-zero) is restarted up to the burst limit, then gives up.
run qgreet-probe-crash bash -c 'exit 101' >/dev/null || true
sleep 3
n=$(systemctl --user show -p NRestarts --value qgreet-probe-crash 2>/dev/null || echo 0)
awk -v n="$n" 'BEGIN{exit !(n>=1)}' || fail "crash was not restarted (NRestarts=$n)"
echo "  crash: restarted ${n} times then bounded (fail open)"

# 4. READY then clean exit 0 (unlock) ends inactive/success with no restart.
run qgreet-probe-unlock bash -c 'sleep 0.5; systemd-notify --ready; sleep 1; exit 0' >/dev/null
sleep 1.5
[ "$(systemctl --user is-active qgreet-probe-unlock)" = inactive ] || fail "unlock did not end inactive"
[ "$(systemctl --user show -p Result --value qgreet-probe-unlock)" = success ] || fail "unlock result != success"
echo "  unlock: inactive (dead), Result=success"
echo "PASS: Type=notify start waits for READY, never deadlocks, and fail-open exit 0 is never restarted"
```

  Probes 5 and 6 use two throwaway unit files in the user runtime dir (`/run/user/$UID/systemd/user/`), because `Requisite` needs a named unit systemd already knows. They are removed and `daemon-reload`ed in the same trap:

```bash
# 5. Requisite: a manual start while niri is inactive fails cleanly (no second compositor).
# 6. A session-style start (niri WantedBy-pulls qgreet) succeeds; stopping niri stops qgreet.
```

- [ ] **Step 2: Run it and confirm each line.**

Run: `timeout 120 tests/m7-launch.sh`
Expected: `PASS: ...` with the four explanation lines. (Measured baseline from de-risking: ready ~3.1 s, exit0 ~1.1 s with `NRestarts=0`, crash 3 restarts, unlock inactive/success.)

- [ ] **Step 3: Add the `just` recipe.**

```make
# M7: prove the Type=notify launch contract with real transient user units
launch-check:
    tests/m7-launch.sh
```

Run: `just launch-check` -> PASS. `just check` -> green (unaffected).

- [ ] **Step 4: Commit.**

```bash
git add tests/m7-launch.sh justfile
git commit -m "test(nix): prove the blocking-start/READY/fail-open launch contract (M7)"
```

---

### Task 4: Recovery path, tested

**Files:**
- Create: `tests/recovery.sh`
- Modify: `justfile` (add `recovery-check`)
- Modify: `docs/FAILURES.md`

**Interfaces:**
- Produces: the exact recovery commands (also documented in `docs/VERIFY-ON-HARDWARE.md` Task 6).

- [ ] **Step 1: Write `tests/recovery.sh` against decoy processes.**

```bash
#!/usr/bin/env bash
# The documented recovery recipe must kill a stuck greeter. We use decoys whose
# argv[0] makes `pkill -f` match exactly what a real run would.
set -euo pipefail
fail() { echo "FAIL: $*" >&2; exit 1; }
cleanup() { pkill -f 'qgreet-render' >/dev/null 2>&1 || true; pkill -f 'qgreetd' >/dev/null 2>&1 || true; }
trap cleanup EXIT
setsid bash -c 'exec -a qgreetd sleep 300' & d=$!
setsid bash -c 'exec -a qgreet-render sleep 300' & r=$!
sleep 0.3
kill -0 "$d" && kill -0 "$r" || fail "decoys did not start"
# the installed-system recovery recipe (equivalent of `just panic`):
pkill -f 'qgreet-render' >/dev/null 2>&1 || true
pkill -f 'qgreetd' >/dev/null 2>&1 || true
sleep 0.5
kill -0 "$d" 2>/dev/null && fail "qgreetd survived the recovery recipe"
kill -0 "$r" 2>/dev/null && fail "qgreet-render survived the recovery recipe"
echo "PASS: pkill recovery recipe clears a stuck greeter"
```

- [ ] **Step 2: Run it.**

Run: `bash -n tests/recovery.sh && timeout 30 tests/recovery.sh`
Expected: `PASS: ...`.

- [ ] **Step 3: Add the `just` recipe and document the recipe.**

```make
# M7: the documented recovery recipe clears a stuck greeter (decoy processes)
recovery-check:
    tests/recovery.sh
```

In `docs/FAILURES.md` add a "M7 recovery" subsection with the three documented paths:
1. `Ctrl+Alt+F2`, log in, `systemctl --user stop qgreet` (stops the unit cgroup and children).
2. Installed equivalent of `just panic`: `pkill -f qgreet-render; pkill -f qgreetd`.
3. When the greeter is not on screen, delete/repair `~/.config/qgreet/config.json` or point `videoDirectory` at an existing folder, then `systemctl --user restart qgreet`.

And the three named conditions (crash loop, missing layer-shell, no video directory) with their defined lesser behaviour, cross-referencing failure-matrix rows 1/4/7.

- [ ] **Step 4: Run the gate and commit.**

Run: `just recovery-check` -> PASS; `just check` -> green.

```bash
git add tests/recovery.sh justfile docs/FAILURES.md
git commit -m "test(nix): recovery recipe + docs for a stuck greeter (M7)"
```

---

### Task 5: Document the launch lines (niri color, Noctalia wrapper) and record decisions

**Files:**
- Modify: `docs/ARCHITECTURE.md` (section 3 and section 5)
- Modify: `docs/DECISIONS.md`

**Interfaces:**
- Consumes: the first-frame color (read, not guessed) and the unit shape (Task 2).
- Produces: the exact niri config lines that Task 6 hands to the owner.

- [ ] **Step 1: Confirm the first-frame color from the code (do not guess).**

The first committed frame is `Frame::solid_dark()` at `crates/qgreet-render/src/wl/mod.rs:2068`; `draw_current` clears with `clear_color(0.0, 0.0, 0.0, 1.0)` (`crates/qgreet-render/src/gl/mod.rs:1838`) and skips the gradient when `frame.solid`. Therefore the first frame is **pure black `#000000`**. The unit test `gl::tests::solid_dark_frame_carries_no_media_or_ui` already pins it. `niri`'s default `layout { background-color }` is `#003300` (from the niri Layout docs).

- [ ] **Step 2: Add the exact niri lines to `docs/ARCHITECTURE.md` section 3.**

```kdl
// make niri's pre-first-frame background match qGreet's first frame (pure black)
layout {
    background-color "#000000"
}

// start Noctalia only after the greeter is ready (or has failed open)
spawn-at-startup "sh" "-c" "systemctl --user start qgreet.service; exec <current Noctalia command>"
```
State the contract: `systemctl --user start` returns at `READY=1` (or the process exit / 5 s / `TimeoutStartSec=15s`), and the `;` means the `exec` runs in every case (never trap the user).

- [ ] **Step 3: Add the M7 `docs/DECISIONS.md` entries (date 2026-12-06).**

- The blocking-start contract, measured on systemd 262: READY at 3 s -> `systemctl --user start` returned at ~3.1 s while the process lived 60 s; exit 0 before READY -> returned at ~1.1 s (rc=1, `Result=protocol`), so no deadlock; the wrapper's `;` proceeds.
- `RestartPreventExitStatus=0`: `Restart=on-failure` alone restarts a `Type=notify` unit that exits 0 before READY (measured 3 restarts -> `start-limit-hit`); with `RestartPreventExitStatus=0` exit 0 is never restarted (measured `NRestarts=0`) while a non-zero exit still restarts (measured 3). Unlock path (READY then exit 0) ends `inactive (dead)`, `Result=success`, `ExecMainStatus=0`.
- First-frame color is `#000000` (cite the code locations above); niri default `background-color` is `#003300`; the module/docs set `#000000`.

- [ ] **Step 4: Run the gate and commit.**

Run: `just check` -> green (docs only).

```bash
git add docs/ARCHITECTURE.md docs/DECISIONS.md
git commit -m "docs(nix): M7 launch contract, niri color match and Noctalia wrapper (M7)"
```

---

### Task 6: Owner `[U]` boot steps

**Files:**
- Modify: `docs/VERIFY-ON-HARDWARE.md`
- Modify: `PLAN.md` (M7 `[U]` boxes point at the new section)

**Interfaces:**
- Consumes: the niri lines (Task 5), the unit (Task 2).
- Produces: the exact commands the owner runs and the exact things to paste back.

- [ ] **Step 1: Add a `## M7 - real boot` section with three ordered steps.**

(a) **Manual start inside the running niri session** (do this first; do not enable autologin yet):
```bash
systemctl --user start qgreet            # blocks until READY=1 (or failure)
systemctl --user status qgreet | head -6 # expect active (running), then inactive (dead) after unlock
# look: the greeter covers the screen; swipe/Enter unlock; nothing left running:
systemctl --user is-active qgreet        # expect: inactive
pgrep -a qgreet || echo "no greeter resident"
```
Paste back: the `status` head, `is-active`, and `journalctl --user -u qgreet -b -o short-monotonic | grep -E 'first frame presented|READY sent|renderer spawned'`.

(b) **The Noctalia wrapper** (edit `~/.config/niri/config.kdl`): replace the current `spawn-at-startup` line with the Task 5 wrapper, restart niri. Paste back: the exact line and `journalctl --user -b -o short-monotonic -u qgreet -u niri | grep -E 'Started|READY|spawn'`.

(c) **Full tty1 autologin boot**: enable `services.qgreet` in the NixOS config, `nixos-rebuild switch` (or `boot`), reboot. Paste back:
```bash
journalctl -b -o short-monotonic | grep -E 'niri.service|qgreet.service|reached target graphical'
```
Look for, in order: `niri.service` started, then `qgreet.service` started/first-frame, then Noctalia. **No green (`#003300`) flash** before the greeter; the first greeter frame is black.

- [ ] **Step 2: Add the "what to look for / what to paste" table and the ordering check.**

Include: no wallpaper/background flash before qGreet (first-frame color match), `niri.service` before `qgreet.service` before the Noctalia spawn in the journal timestamps, unlock exits 0 and the unit does not restart, `kill -SEGV` of `qgreet-render` shows the greeter return, three fast `kill -SEGV`s land on the desktop, and `volume` equals the configured value at the first frame of audio.

- [ ] **Step 3: Update the `PLAN.md` M7 `[U]` boxes to point here, then commit.**

Run: `just check` -> green.

```bash
git add docs/VERIFY-ON-HARDWARE.md PLAN.md
git commit -m "docs(verify): M7 real-boot steps for the owner (M7)"
```

---

### Task 7: Flake checks (module evaluation; optional VM)

**Files:**
- Modify: `flake.nix`

**Interfaces:**
- Consumes: `self.packages.${system}.default` (Task 1), the module (Task 2).
- Produces: `checks.package`, `checks.module`, and (if feasible) `checks.vm`.

- [ ] **Step 1: Add `checks.module` (evaluation + `systemd-analyze verify`).**

```nix
checks = forAll (system: let
  pkgs = pkgsFor system;
  nixos = nixpkgs.lib.nixosSystem {
    inherit system;
    modules = [ self.nixosModules.default {
      services.qgreet.enable = true;
      services.qgreet.autologin.user = "tester";
      users.users.tester.isNormalUser = true;
      # ExecStart must exist for `systemd-analyze verify`.
      services.qgreet.package = pkgs.writeShellScriptBin "qgreetd" "exit 0";
      programs.niri.enable = true;
    } ];
  };
in {
  package = self.packages.${system}.default;
  module = pkgs.runCommand "qgreet-module-check" { nativeBuildInputs = [ pkgs.systemd ]; } ''
    mkdir -p units
    cp ${pkgs.writeText "qgreet.service" nixos.config.systemd.user.units."qgreet.service".text} units/qgreet.service
    cp ${pkgs.writeText "niri.service"  nixos.config.systemd.user.units."niri.service".text}  units/niri.service
    for u in pipewire wireplumber; do
      printf '[Unit]\nDescription=%s stub\n\n[Service]\nType=simple\nExecStart=/bin/true\n' "$u" > "units/$u.service"
    done
    # The generated unit must carry the M7 keys, and verify must accept it.
    grep -q 'Requisite=niri.service'            units/qgreet.service
    grep -q 'RestartPreventExitStatus=0'        units/qgreet.service
    grep -q 'Type=notify'                        units/qgreet.service
    SYSTEMD_UNIT_PATH="$PWD/units" systemd-analyze verify units/qgreet.service
    touch $out
  '';
});
```

- [ ] **Step 2: Run the check.**

Run: `nix build .#checks.x86_64-linux.module -L 2>&1 | tail -20`
Expected: succeeds (eval + `systemd-analyze verify`).

- [ ] **Step 3: Attempt a NixOS VM test; keep it only if it is feasible.**

Add (separate attribute, so a slow test can be evaluated independently):
```nix
checks.vm = pkgs.testers.runNixOSTest {
  name = "qgreet-launch";
  nodes.machine = {
    programs.niri.enable = true;
    services.qgreet.enable = true;
    services.qgreet.autologin.user = "tester";
    users.users.tester.isNormalUser = true;
  };
  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("niri.service", user="tester", timeout=60)
    machine.succeed("systemctl --user -M tester@ list-unit-files | grep qgreet")
  '';
};
```
  This asserts the module's autologin + user unit in a real boot; a headless test VM has no DRM, so niri may fail to start — that is exactly the feasibility decision in the next step.
Run: `nix build .#checks.x86_64-linux.vm -L 2>&1 | tail -30`.

Decision:
- If it boots and the assertion passes in reasonable time, keep `checks.vm` and tick the M7 box "NixOS VM test ... enables `services.qgreet` and evaluates" with its output.
- If the VM cannot boot niri (no DRM in the test VM) or is too slow/flaky, **remove `checks.vm` from `checks`** and record in `docs/DECISIONS.md` that the substitute is `checks.module` (evaluation + `systemd-analyze verify`) plus `tests/m7-launch.sh` (real transient-unit launch contract), with the full boot delegated to the owner's `[U]` step. This is a clearly stated substitute, which the owner allowed.

- [ ] **Step 4: Run the whole gate.**

Run: `nix flake check -L 2>&1 | tail -30` and `just check`.
Expected: `all checks passed!`; `just check` green.

- [ ] **Step 5: Commit.**

```bash
git add flake.nix
git commit -m "test(nix): module evaluation/verify check and launch test wiring (M7)"
```

---

### Task 8: M8 prep (README, CHANGELOG, local tag) and tick the plan

**Files:**
- Modify: `README.md`
- Create: `CHANGELOG.md`
- Modify: `PLAN.md`
- Modify: `docs/DECISIONS.md` (only if a check/substitute decision from Task 7 needs recording)

**Interfaces:**
- Produces: the release artifacts; **does not** start M8 beyond these files.

- [ ] **Step 1: Rewrite `README.md`** with four sections: Install (`nix build`, the NixOS module snippet, the niri lines), Config (link `docs/CONFIG.md` + a minimal example), Launch (the unit + READY contract + ordering), Recovery (the Task 4 recipe). Keep it short; link the docs for detail.

- [ ] **Step 2: Create `CHANGELOG.md`** with a `## 0.3.0` section: no-password swipe-up greeter for a direct niri login; video background with shuffle bag; frosted-glass card; fail-open supervisor + renderer; audio gate with per-slot output; NixOS module + packaging. List the still-open `[U]` items.

- [ ] **Step 3: Tick the `PLAN.md` M7 `[S]` boxes** with the evidence (command output) from Tasks 1-7. Leave every `[U]` box unticked and pointing at `docs/VERIFY-ON-HARDWARE.md` Task 6. Tick the M7 recovery box with the Task 4 test.

- [ ] **Step 4: Full gate + flake check.**

Run: `just check` -> green; `just nix-check` -> `all checks passed!`; `just deny` -> clean.

- [ ] **Step 5: Commit and prepare the local tag (do not push).**

```bash
git add README.md CHANGELOG.md PLAN.md docs/DECISIONS.md
git commit -m "docs: M7 results, README and CHANGELOG for the 0.3.0 release (M8 prep)"
git tag -a v0.3.0 -m "qGreet v0.3.0"      # local only; do NOT push
git --no-pager log --oneline -5
git status --short
```

- [ ] **Step 6: Report and stop.** Output what changed, evidence per M7 acceptance box, deviations (also in `docs/DECISIONS.md`), and the exact `[U]` steps now waiting for the owner. Do not start M8.

---

## Self-Review

**1. Spec coverage.** Owner TASKS: (1) package -> Task 1; (2) module + config layering + autologin + unit + assertions + documented lines -> Tasks 2 and 5; (3) checks + VM/substitute -> Task 7 (plus Task 3 as the stated substitute); (4) recovery -> Task 4; (5) owner `[U]` boot steps -> Task 6; (6) M8 prep (README/CHANGELOG/tag) -> Task 8. PLAN M7 boxes: package build/wrap -> Task 1; VM/eval + `systemd-analyze verify` -> Task 7; the three `[U]` boot/ordering/resident-memory boxes -> Task 6; recovery box -> Task 4. Launch design (autologin -> niri -> notify unit; overlay/keyboard; Noctalia wrapper; background-color) -> Tasks 2, 5, 6, with the notify contract proven in Task 3.

**2. Step scan.** Every step is one checkable action; code blocks are the exact module keys, unit-text assertions, nix expressions and the tests, not transcribed implementations. The one placeholder (`<the Step 1 expression>`, `<current Noctalia command>`) is explicitly the owner's real command, which the plan must not invent.

**3. Type consistency.** `services.qgreet.package`, `autologin.user`, `settings` are the module's existing option names; `systemd.user.units."qgreet.service".text` is the real nixpkgs attribute (verified); `RestartPreventExitStatus`/`Requires` are real systemd keys (verified). Task 7 overrides `services.qgreet.package` with a `writeShellScriptBin` stub so `ExecStart` exists for verify, matching Task 1's `packages.default`.

**4. Review Focus.** (1) Restart-on-fail-open -> Task 2 Step 2 + Task 3 probe 2; (2) blocking-start deadlock -> Task 3 probe 1/2; (3) `LIBVA_DRIVERS_PATH` override -> Task 1 Step 4; (4) dev-var leak -> Task 1 Step 3; (5) autologin tty/user + ordering -> Task 2 assertions + Task 6.

**5. Proportion.** Eight tasks against an owner design that is itself detailed; the plan fixes names, values and tests and leaves bodies to the implementer. No task is a transcript.
