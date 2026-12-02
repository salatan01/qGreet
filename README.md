# qGreet (v0.3, Rust)

A no-password, swipe-up greeter for a direct Niri login on NixOS: looping video background,
frosted-glass clock box, fail-open crash policy.

Start here, in this order: `AGENTS.md` -> `PLAN.md` -> `docs/ARCHITECTURE.md`
-> `docs/CONFIG.md` -> `docs/PROTOCOL.md`.

    direnv allow      # or: nix develop
    just check        # fmt + clippy + tests; must be green before and after every change

`reference/v0.2-core/` is the tested Rust core from the abandoned Quickshell/QML build,
kept as porting material for milestone M1. It is not part of the workspace.
