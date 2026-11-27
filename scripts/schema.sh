#!/usr/bin/env bash
# The contract's JSON schema, from the messages (contracts/hatom/src/bin/schema.rs, cosmwasm-schema's
# write_api!). The binary writes into schema/ under its working directory: it runs in a temporary
# one, and the result replaces the output directory, so a message gone from the code leaves no file
# behind. Run it after a message changes, then scripts/ts-codegen.sh.
#   scripts/schema.sh [out_dir]     (from the repo root; default contracts/hatom/schema: hatom.json, raw/)
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${1:-contracts/hatom/schema}
ROOT=$PWD
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
(cd "$WORK" && cargo run --quiet --locked --manifest-path "$ROOT/Cargo.toml" -p hatom --bin schema >/dev/null)
rm -rf "$OUT"
mkdir -p "$(dirname "$OUT")"
cp -R "$WORK/schema" "$OUT"
