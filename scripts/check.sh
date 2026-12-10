#!/usr/bin/env bash
# Run the checks CI runs on every push, before pushing.
#
# Covers the "Linux tests" and "Dependency policy" jobs in
# .github/workflows/ci.yml: the qualification tests, the workspace tests,
# the vendored rs-matter tests at the pinned matter-bridge-rs revision, and
# cargo-deny on both lockfiles. It leaves out the release build and the
# container image, which rarely fail on their own and take much longer.
#
# Needs cargo, python3, git and cargo-deny (`cargo install --locked cargo-deny`).
# Keep this in step with ci.yml when a job changes.
set -euo pipefail

cd "$(dirname "$0")/.."

if ! cargo deny --version >/dev/null 2>&1; then
    echo "cargo-deny is missing: cargo install --locked cargo-deny" >&2
    exit 1
fi

vendored_features=strict-fabric-storage,groups,max-group-endpoints-per-fabric-128,max-groups-per-fabric-32,max-group-keys-per-fabric-5

rev=$(sed -n 's/^rs-matter-node-core = { git = "https:\/\/github.com\/Monofin\/matter-bridge-rs", rev = "\([0-9a-f]*\)" }$/\1/p' Cargo.toml)
test -n "$rev" || { echo "no pinned matter-bridge-rs revision in Cargo.toml" >&2; exit 1; }

pinned=$(mktemp -d)
trap 'rm -rf "$pinned"' EXIT
git clone --quiet https://github.com/Monofin/matter-bridge-rs "$pinned"
git -C "$pinned" checkout --quiet "$rev"

step() { printf '\n== %s\n' "$*"; }

# Dependency policy first: a yanked crate or a new advisory fails here
# without any change in this repository.
step "Dependency policy"
cargo deny --log-level warn --manifest-path ./Cargo.toml --workspace --locked --all-features check
step "Vendored test dependency policy"
cargo deny --log-level warn --manifest-path "$pinned/vendor/rs-matter-node-core/Cargo.toml" \
    --config "$PWD/deny.toml" --locked --features "$vendored_features" check

step "Qualification tests"
python3 -m unittest discover -s qualification -p "test_*.py"

step "Workspace tests"
cargo test --locked --workspace --all-targets

step "Vendored strict fabric persistence and group capacity"
cargo test --locked --manifest-path "$pinned/vendor/rs-matter-node-core/Cargo.toml" \
    --features "$vendored_features" --lib -- --nocapture

step "Vendored exact change tracking and concurrent reporters"
cargo test --locked --manifest-path "$pinned/vendor/rs-matter-im/Cargo.toml"

step "All CI checks passed"
