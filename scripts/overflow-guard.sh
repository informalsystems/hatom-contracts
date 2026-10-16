#!/usr/bin/env bash
# Overflow checks stay on in every crate of the wasm build, the dependencies included (without
# them a sum can wrap inside cosmwasm-std in the release wasm). Refuses a tree
# or an environment that builds without them; scripts/build.sh runs it first.
#   scripts/overflow-guard.sh [tree]      (default: this repository)
# scripts/test-overflow-guard.sh holds it to each condition below.
set -euo pipefail
cd "${1:-$(dirname "$0")/..}"
fail() { echo "build: $*" >&2; exit 1; }
# Cargo's release profile has them off unless told otherwise: `[profile.release]` itself must say
# `overflow-checks = true` (a deleted line, a merge that drops it or a renamed profile would
# pass a guard that only refused an explicit "off").
awk '/^\[/ { release = ($0 ~ /^\[profile\.release\][[:space:]]*(#.*)?$/) }
     release && /^[[:space:]]*overflow-checks[[:space:]]*=[[:space:]]*true[[:space:]]*(#.*)?$/ { on = 1 }
     END { exit !on }' Cargo.toml || fail "Cargo.toml's [profile.release] doesn't set overflow-checks = true (cargo's release default is off)"
# No override may turn them off for a crate.
if grep -Eq '^[[:space:]]*overflow-checks[[:space:]]*=[[:space:]]*false' Cargo.toml; then
  fail "Cargo.toml turns overflow checks off for a crate; they stay on everywhere"
fi
# The two other places a build can turn them off: a cargo config in the
# tree (a profile there, or rustflags), a member's own included (cargo reads the configs from the
# directory it is run in up to the root), and the environment (the profile's
# variable, or rustflags).
for f in .cargo/config .cargo/config.toml contracts/*/.cargo/config contracts/*/.cargo/config.toml; do
  if [[ -f $f ]] && grep -Eq 'overflow-checks[[:space:]]*=[[:space:]]*(false|off|no|n|0)' "$f"; then
    fail "$f turns overflow checks off; they stay on everywhere"
  fi
done
off='^(false|off|no|n|0)$'
if [[ "${CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS:-}" =~ $off || "${RUSTFLAGS:-} ${CARGO_ENCODED_RUSTFLAGS:-} ${CARGO_BUILD_RUSTFLAGS:-}" == *overflow-checks* ]]; then
  fail "the environment sets overflow checks (CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS or rustflags); unset it"
fi
