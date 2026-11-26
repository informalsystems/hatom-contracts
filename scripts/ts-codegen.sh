#!/usr/bin/env bash
# The TypeScript types and client of the contract, from the committed JSON schema
# (contracts/hatom/schema/), the way hydro generates its own; hydro-fe copies ts_types/ into its
# app/ts_types/. Run it after the schema changes. Needs node (npx).
#   scripts/ts-codegen.sh       → ts_types/HatomBase.types.ts, ts_types/HatomBase.client.ts
# ts-codegen 1.7.2: the last version whose clients use cosmjs (@cosmjs/cosmwasm-stargate); from
# 1.8.0 they use interchainjs, which hydro-fe does not (hydro pins 1.7.2 for this, hydro PR #357).
set -euo pipefail
cd "$(dirname "$0")/.."
npx --yes @cosmwasm/ts-codegen@1.7.2 generate --plugin client --schema ./contracts/hatom/schema \
  --out ./ts_types --name HatomBase --no-bundle
