#!/usr/bin/env bash
# Build the contract in the optimizer image (cosmwasm/optimizer:0.17.0: its own compile, `bob`, and
# its wasm-opt, so the checksum stays reproducible), with two changes to its optimization:
# - wasm-opt's inlining of single-caller functions is capped (`-ocimfs 100`; unlimited by
#   default): uncapped, it merges a handler and every helper it calls once into one function,
#   whatever their `#[inline(never)]`, toward wasmvm's 100-locals store check (the Hub's);
# - a second pass for size (-Oz, repeated until it no longer shrinks: `--converge`).
# Then scripts/check-wasm.sh: it fails on an artifact the Hub's wasmvm would refuse at store, or
# past our margins (≤ 64 locals per function, the Hub's code size).
#   scripts/build.sh            → artifacts/hatom.wasm, artifacts/checksums.txt
set -euo pipefail
cd "$(dirname "$0")/.."
# Overflow checks stay on in every crate, the dependencies included (Cargo.toml's release profile):
# scripts/overflow-guard.sh refuses a tree or an environment without them.
scripts/overflow-guard.sh
OPT="-ocimfs 100 --signext-lowering"
docker run --rm -v "$PWD":/code --mount type=volume,source=hatom_cache,target=/target \
  --mount type=volume,source=registry_cache,target=/usr/local/cargo/registry --entrypoint /bin/sh cosmwasm/optimizer:0.17.0 -c "
    set -e; export PATH=\"\$PATH:/root/.cargo/bin\"; cd /code && mkdir -p artifacts
    rm -f /target/wasm32-unknown-unknown/release/*.wasm
    /usr/local/bin/bob
    wasm-opt -Os $OPT /target/wasm32-unknown-unknown/release/hatom.wasm -o artifacts/hatom.wasm
    wasm-opt -Oz --converge $OPT artifacts/hatom.wasm -o artifacts/hatom.wasm
    cd artifacts && sha256sum hatom.wasm > checksums.txt"
cat artifacts/checksums.txt
scripts/check-wasm.sh
