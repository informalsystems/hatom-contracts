#!/usr/bin/env bash
# The standing checks, run before a release:
#   scripts/check.sh
# 1. The wasm build's guard on overflow checks, on each way a tree or an environment could lose
#    them (scripts/test-overflow-guard.sh).
# 1b. scripts/basket-from-delegations.sh against canned gaiad answers.
# 2. The suite (a debug build) and clippy.
# 3. The suite on the release profile, the one the wasm is built with: overflow checks as
#    `[profile.release]` sets them, in every crate; a sum that wraps or traps only there fails here.
#    `panic = "unwind"` for the test harness only (with the profile's `abort`, cargo builds two
#    copies of each dependency and the suite doesn't compile).
# 4. The generated files match the code, into temporary directories (the tree is not touched): the
#    JSON schema (contracts/hatom/schema/) against scripts/schema.sh's output, and ts_types/ against
#    scripts/ts-codegen.sh's output from the committed schema. Needs node (npx).
# scripts/build.sh (the wasm, scripts/check-wasm.sh) and scripts/e2e.sh are separate.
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
echo "== 4. the generated files match the code"
GEN=$(mktemp -d)
trap 'rm -rf "$GEN"' EXIT
scripts/schema.sh "$GEN/schema"
if ! diff -ru contracts/hatom/schema "$GEN/schema"; then
  echo "check: contracts/hatom/schema/ is stale: run scripts/schema.sh, then scripts/ts-codegen.sh, and commit" >&2
  exit 1
fi
scripts/ts-codegen.sh "$GEN/ts_types" >/dev/null
if ! diff -ru ts_types "$GEN/ts_types"; then
  echo "check: ts_types/ is stale: run scripts/ts-codegen.sh and commit" >&2
  exit 1
fi
echo "check: all passed"
