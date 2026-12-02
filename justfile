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
    # keep the fault injector compiling; it is cfg'd out of the default build
    cargo clippy -p qgreet-render --features fault-injection --all-targets -- -D warnings
test:
    cargo build -q -p qgreet-fake-render
    cargo nextest run --workspace
    cargo nextest run -p qgreet-render --features fault-injection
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
# dev on the real qSets library: video directory ~/qSets/qGreet, audio off, volume untouched,
# frame pacing logged. History/cache stay under .dev/ (XDG_STATE_HOME from .envrc, XDG_CACHE_HOME here).
dev-real:
    @mkdir -p "$PWD/.dev/cache"
    QGREET_CONFIG="$PWD/dev/config.real.json" QGREET_FRAME_STATS=1 XDG_CACHE_HOME="$PWD/.dev/cache" just dev

# nix
nix-check:
    nix flake check --no-build
nix-build:
    nix build .#default

# fail-open escape hatch if a dev run ever grabs the screen
panic:
    -pkill -f qgreet-render
    -pkill -f qgreetd
