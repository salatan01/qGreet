# AGENTS.md - instructions for the coding agent (opencode)

You are building qGreet v0.3: a Rust-only, no-password, swipe-up greeter for a direct Niri
login. The design is settled. Do not redesign; implement `PLAN.md` against
`docs/ARCHITECTURE.md`, `docs/CONFIG.md`, `docs/PROTOCOL.md`. If reality contradicts a doc
(a crate API differs, a protocol is missing), choose the smallest deviation, record it in
`docs/DECISIONS.md` (date, what, why), and keep going. Ask the owner only when a decision is
marked as theirs or cannot be settled by evidence.

## Read order
`README.md` -> `PLAN.md` -> `docs/ARCHITECTURE.md` -> `docs/CONFIG.md` -> `docs/PROTOCOL.md`.
`reference/v0.2-core/` is porting material only (it is NOT in the workspace).

## Workflow
1. Work on exactly one milestone at a time, in order (M0 -> M8).
2. Start from green: `just check`. Finish on green. Commit per logical step with a clear
   message. Never leave the tree red.
3. Tick boxes in `PLAN.md` only with evidence (command output or screenshot path in the
   commit/PR text). Never tick a **[U]** box; write steps into `docs/VERIFY-ON-HARDWARE.md`
   and stop at that point to report to the owner.
4. Test-first for logic in `qgreet-core` and `qgreetd`. Prefer real processes and real files
   (tempdirs, fake `wpctl`, `qgreet-fake-render`) over mocks.
5. When something fails at run time, capture the exact log (`RUST_LOG=debug`), reproduce with
   a test, fix, keep the test.

## Hard rules
- **Fail open.** No code path may leave the user without a desktop. When in doubt, exit 0.
- `qgreetd`, `qgreet-core`, `qgreet-proto`: `#![forbid(unsafe_code)]`; no `unwrap`,
  `expect`, `panic!`, `todo!`, indexing that can panic (clippy enforces this). Every
  fallible call is handled or deliberately logged. No C-linked or graphics/media crates in
  their dependency tree (check with `cargo tree`).
- `qgreet-render`: `unsafe` only around FFI/GL, each block with a `// SAFETY:` comment.
  Wrap each frame and each IPC/mpv event handler so a panic becomes an error log and an
  exit with a non-zero code (the supervisor will restart), never a hang.
- Never block the supervisor: no unbounded waits, every external command has a timeout.
- No PAM, no authentication, no Qt/QML, no X11, no network access at run time.
- Do not touch, copy from or reference qLock. It is a separate project.
- The cursor is never visible. Unlock exits with code 0.

## Dev-machine safety (assume you run on the owner's real desktop, with or without a GPU session)
The PLAN's **[S]** checks need only what `nix develop` provides (headless compositor, software
GL, fake `wpctl`); they never need the real PipeWire, a real Niri session or the real `qgreet`
unit. Do not stop or start the real user unit from the agent; that is a **[U]** step.
- `QGREET_DRY_VOLUME=1` is set by `.envrc`; in that mode audio always stays muted, and
  `dev/config.json` also sets `"audio": false`. Never unset either for development runs. Never run
  `wpctl set-*` yourself. Tests that need volume use the fake `wpctl` (`QGREET_WPCTL`).
- Never run the renderer as a layer-shell overlay on the real session during development.
  Use `--windowed` or the headless compositor (`scripts/headless.sh`). If a run ever grabs
  the screen: switch to a tty (Ctrl+Alt+F2) and run `just panic`.
- History and config for dev runs live under `.dev/` and `dev/config.json`
  (see `.envrc`); never write to `~/.config/qgreet` or `~/.local/state/qgreet`.
- Do not install anything outside the nix devShell; do not edit system configuration.

## Commands
```
just check        # fmt-check + clippy -D warnings + nextest (the gate)
just fixtures     # generate test videos (ffmpeg)
just shot         # windowed render in headless weston, screenshot to shots/
just dev          # supervisor + renderer windowed on the current desktop (volume untouched)
just deny / audit # supply chain
just nix-check    # nix flake check --no-build
just panic        # kill a stuck qgreet
```
If `rustup` tries to download a toolchain, you are outside the devShell: run `nix develop`.

## Code conventions
- Edition 2024, `rustfmt.toml` as given, `thiserror` for library errors, `tracing` for logs
  (never `println!`; stdout/stderr printing is linted).
- Small modules, one responsibility each, layout as in `docs/ARCHITECTURE.md` section 4.
- Add a dependency only by adding it to `[workspace.dependencies]` first (pinned) and then
  `dep = { workspace = true }`. Justify new dependencies in `docs/DECISIONS.md`.
- Config and protocol changes require a doc change in the same commit.

## Reporting
At the end of each milestone, output: what changed, evidence for each acceptance box,
deviations (also in `docs/DECISIONS.md`), and the exact [U] steps now waiting for the owner.
