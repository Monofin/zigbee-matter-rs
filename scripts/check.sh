#!/usr/bin/env bash
# Run the checks CI runs on every push, before pushing.
#
# Covers the "Linux tests" and "Dependency policy" jobs in
# .github/workflows/ci.yml: the qualification tests, the workspace tests and
# cargo-deny. Weft, the Matter stack, comes from Monofin/weft, whose own
# tests run there. It leaves out the release build and the
# container image, which rarely fail on their own and take much longer.
#
# Needs cargo, python3, git and cargo-deny (`cargo install --locked cargo-deny`).
# tests/live_inventory.rs runs the bridge itself, uncommissioned, on the
# interface of the default route, which needs an IPv6 address. In a container,
# use a network with IPv6 (`docker network create --ipv6 NAME`).
# Keep this in step with ci.yml when a job changes.
set -euo pipefail

cd "$(dirname "$0")/.."

if ! cargo deny --version >/dev/null 2>&1; then
    echo "cargo-deny is missing: cargo install --locked cargo-deny" >&2
    exit 1
fi

step() { printf '\n== %s\n' "$*"; }

# Dependency policy first: a yanked crate or a new advisory fails here
# without any change in this repository.
step "Dependency policy"
cargo deny --log-level warn --manifest-path ./Cargo.toml --workspace --locked --all-features check

step "Qualification tests"
python3 -m unittest discover -s qualification -p "test_*.py"

step "Workspace tests"
cargo test --locked --workspace --all-targets

step "All CI checks passed"
