#!/usr/bin/env bash
# scripts/overflow-guard.sh against each way a build could lose its overflow checks: a copy of
# this tree's Cargo.toml in a scratch tree, one condition at a time. Run by scripts/check.sh.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
n=0
# case <passes|refused> <what> <setup commands, run in a fresh tree> [VAR=value ...]
case_() {
  local want=$1 what=$2 setup=$3; shift 3
  local t="$tmp/$((++n))"; mkdir -p "$t"; cp "$here/../Cargo.toml" "$t/Cargo.toml"
  (cd "$t" && eval "$setup")
  local got=passes
  env -u CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_BUILD_RUSTFLAGS "$@" "$here/overflow-guard.sh" "$t" 2>/dev/null || got=refused
  [[ $got == "$want" ]] || { echo "test-overflow-guard: $what: $got, expected $want" >&2; exit 1; }
}
cfg() { mkdir -p "$(dirname "$1")"; printf '%s\n' "$2" > "$1"; }
case_ passes  "the tree as it is" ":"
case_ refused "Cargo.toml: the overflow-checks = true line deleted (the release default is off)" "grep -v '^overflow-checks = true' Cargo.toml > c && mv c Cargo.toml"
case_ refused "Cargo.toml: the line commented out" "sed 's/^overflow-checks = true/# overflow-checks = true/' Cargo.toml > c && mv c Cargo.toml"
case_ refused "Cargo.toml: the release profile renamed (the line under another profile)" "sed 's/^\[profile.release\]$/[profile.dist]/' Cargo.toml > c && mv c Cargo.toml"
case_ refused "Cargo.toml: the line moved under a package override only" "grep -v '^overflow-checks = true' Cargo.toml > c && mv c Cargo.toml && printf '\n[profile.release.package.hatom]\noverflow-checks = true\n' >> Cargo.toml"
case_ refused "Cargo.toml: overflow-checks = false" "sed 's/^overflow-checks = true/overflow-checks = false/' Cargo.toml > c && mv c Cargo.toml"
case_ refused "Cargo.toml: a package override to false" "printf '\n[profile.release.package.cosmwasm-std]\noverflow-checks = false\n' >> Cargo.toml"
case_ refused ".cargo/config.toml: the profile off" "cfg .cargo/config.toml '[profile.release]
overflow-checks = false'"
case_ refused ".cargo/config.toml: rustflags -C overflow-checks=off" "cfg .cargo/config.toml '[build]
rustflags = [\"-C\", \"overflow-checks=off\"]'"
case_ refused ".cargo/config.toml: rustflags -Coverflow-checks=no" "cfg .cargo/config.toml '[build]
rustflags = [\"-Coverflow-checks=no\"]'"
case_ refused ".cargo/config (the old name): every package off" "cfg .cargo/config '[profile.release.package.\"*\"]
overflow-checks = false'"
case_ refused "a contract's own .cargo/config.toml" "cfg contracts/hatom/.cargo/config.toml '[profile.release]
overflow-checks = false'"
case_ passes  "a cargo config that doesn't touch them" "cfg .cargo/config.toml '[net]
git-fetch-with-cli = true'"
case_ refused "CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=false" ":" CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=false
case_ refused "RUSTFLAGS=-C overflow-checks=off" ":" "RUSTFLAGS=-C overflow-checks=off"
case_ refused "CARGO_ENCODED_RUSTFLAGS=-Coverflow-checks=off" ":" CARGO_ENCODED_RUSTFLAGS=-Coverflow-checks=off
case_ refused "CARGO_BUILD_RUSTFLAGS=-C overflow-checks=no" ":" "CARGO_BUILD_RUSTFLAGS=-C overflow-checks=no"
case_ passes  "CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true" ":" CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true
echo "ok: the overflow guard holds on $n conditions"
