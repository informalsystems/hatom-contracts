#!/usr/bin/env bash
# The standing checks, run before a release:
#   scripts/check.sh
# 1. The wasm build's guard on overflow checks, on each way a tree or an environment could lose
#    them (scripts/test-overflow-guard.sh).
# 1b. scripts/basket-from-delegations.sh against canned gaiad answers.
# 2. The suite (a debug build) and clippy, over the workspace: hATOM and the liquid gate.
# 3. The suite on the release profile, the one the wasm is built with: overflow checks as
#    `[profile.release]` sets them, in every crate; a sum that wraps or traps only there fails here.
#    `panic = "unwind"` for the test harness only (with the profile's `abort`, cargo builds two
#    copies of each dependency and the suite doesn't compile).
# scripts/build.sh (both wasms, scripts/check-wasm.sh) and scripts/e2e.sh are separate.
set -euo pipefail
cd "$(dirname "$0")/.."
echo "== 1. the overflow guard"
scripts/test-overflow-guard.sh
echo "== 1b. the basket script"
scripts/test-basket-from-delegations.sh
echo "== 2. the suite (debug) and clippy"
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
echo "== 3. the suite on the release profile"
cargo test --locked --release --config 'profile.release.panic="unwind"'
echo "check: all passed"
