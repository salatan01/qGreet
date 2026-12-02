set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# the gate every change must pass
check: fmt-check lint test

fmt:
    cargo fmt --all
fmt-check:
    cargo fmt --all -- --check
lint:
    cargo clippy --workspace --all-targets -- -D warnings
test:
    # --no-tests=pass: the M0 stubs have no tests yet (nextest >= 0.9 fails otherwise).
    # Remove once M1 lands its first tests; see docs/DECISIONS.md.
    cargo nextest run --workspace --no-tests=pass
build:
    cargo build --workspace --release

# supply chain
deny:
    cargo deny check
audit:
    cargo audit

# media + headless compositor
fixtures:
    scripts/fixtures.sh
# run the renderer in a window inside nested niri, screenshot after 4s
shot name="t4": fixtures
    scripts/niri-nested.sh --shot shots/{{name}}.png --after 4 -- timeout 8 cargo run -q -p qgreet-render -- --windowed
# same, but on a headless sway (CI / sandbox, no display to nest into)
shot-ci name="t4": fixtures
    scripts/headless.sh --shot shots/{{name}}.png --after 4 -- timeout 8 cargo run -q -p qgreet-render -- --windowed
# run the whole thing (supervisor + renderer) windowed on the CURRENT desktop, volume untouched
dev: fixtures
    cargo run -q -p qgreetd -- --windowed

# nix
nix-check:
    nix flake check --no-build
nix-build:
    nix build .#default

# fail-open escape hatch if a dev run ever grabs the screen
panic:
    -pkill -f qgreet-render
    -pkill -f qgreetd
