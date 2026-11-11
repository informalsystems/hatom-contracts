#!/usr/bin/env bash
# Start a throwaway single-validator Gaia chain for the end-to-end tests (scripts/e2e.sh).
#
# Uses a gaiad build with x/liquid + tokenfactory + wasm: v28.0.0, taken from the PATH, which
# checks codes at store as the Hub mainnet does (wasmvm's 100-locals limit, gaia's 1,677,722-byte
# code size) and lets contracts make the Hub's gRPC queries (staking Query/Validator).
# GAIAD overrides it (e.g. v27.3.0: no locals check, 819,200 B, no gRPC).
#   GAIAD=/path/to/gaiad LOCALNET_HOME=/tmp/hatom-localnet scripts/localnet.sh
# Stop with: kill $(cat "$LOCALNET_HOME/gaiad.pid")
# PORT_OFFSET (default 0, the usual ports): added to every port, so a second throwaway chain can run
# beside the first. The home's client.toml points the CLI at it, so scripts/lib.sh reaches the right
# node with no extra flag.
# UNBONDING_TIME (default 600s) and MAX_ENTRIES (default: gaia's, 7): the staking params, for the
# liquid gate's long run (scripts/e2e-gate.sh, E2E_GATE_LONG=1); hATOM's e2e.sh uses the defaults.
set -euo pipefail

GAIAD=${GAIAD:-gaiad}
H=${LOCALNET_HOME:-$PWD/.localnet}
CHAIN_ID=${CHAIN_ID:-hatom-local-1}
DENOM=uatom
KR="--keyring-backend test --home $H"
PORT_OFFSET=${PORT_OFFSET:-0}
UNBONDING_TIME=${UNBONDING_TIME:-600s}
MAX_ENTRIES=${MAX_ENTRIES:-}
RPC_PORT=$((26657 + PORT_OFFSET)); API_PORT=$((1317 + PORT_OFFSET))
GRPC_PORT=$((9090 + PORT_OFFSET)); P2P_PORT=$((26656 + PORT_OFFSET))

if [[ -f "$H/gaiad.pid" ]] && kill -0 "$(cat "$H/gaiad.pid")" 2>/dev/null; then
  echo "already running (pid $(cat "$H/gaiad.pid"))"; exit 0
fi
rm -rf "$H"
$GAIAD init node --chain-id "$CHAIN_ID" --home "$H" --default-denom $DENOM >/dev/null 2>&1

for k in val user user2 operator treasury v2 v3; do $GAIAD keys add $k $KR >/dev/null 2>&1; done
for k in val user user2 operator treasury v2 v3; do
  $GAIAD genesis add-genesis-account "$($GAIAD keys show $k -a $KR)" 1000000000000$DENOM --home "$H"
done
$GAIAD genesis gentx val 500000000000$DENOM --chain-id "$CHAIN_ID" $KR >/dev/null 2>&1
$GAIAD genesis collect-gentxs --home "$H" >/dev/null 2>&1

G="$H/config/genesis.json"
jq --arg ub "$UNBONDING_TIME" --arg me "$MAX_ENTRIES" '
  .app_state.wasm.params.code_upload_access.permission = "Everybody"
  | .app_state.wasm.params.instantiate_default_permission = "Everybody"
  | .app_state.tokenfactory.params.denom_creation_fee = [{"denom":"uatom","amount":"10000000"}]
  | .app_state.liquid.params.global_liquid_staking_cap = "0.250000000000000000"
  | .app_state.liquid.params.validator_liquid_staking_cap = "1.000000000000000000"
  | .app_state.staking.params.unbonding_time = $ub
  | if $me == "" then . else .app_state.staking.params.max_entries = ($me | tonumber) end
  | .app_state.mint.params.inflation_min = "0.100000000000000000"
  | .app_state.mint.minter.inflation = "0.100000000000000000"
  | .app_state.feemarket.params.fee_denom = "uatom"
  | .app_state.feemarket.params.min_base_gas_price = "0.005000000000000000"
  | .app_state.feemarket.params.max_block_utilization = "75000000"
  | .app_state.feemarket.state.base_gas_price = "0.005000000000000000"
  | .app_state.slashing.params.signed_blocks_window = "1000000"
' "$G" > "$G.tmp" && mv "$G.tmp" "$G"

# Fast blocks.
sed -i.bak -e 's/^timeout_commit = .*/timeout_commit = "1s"/' \
           -e 's/^cors_allowed_origins = .*/cors_allowed_origins = ["*"]/' \
           -e "s#^laddr = \"tcp://127.0.0.1:26657\"#laddr = \"tcp://127.0.0.1:$RPC_PORT\"#" \
           -e "s#^laddr = \"tcp://0.0.0.0:26656\"#laddr = \"tcp://0.0.0.0:$P2P_PORT\"#" "$H/config/config.toml"
sed -i.bak -e 's/^minimum-gas-prices = .*/minimum-gas-prices = "0.005uatom"/' \
           -e '/^\[api\]/,/^\[/ s/^enable = false/enable = true/' \
           -e 's/^enabled-unsafe-cors = false/enabled-unsafe-cors = true/' \
           -e "s#^address = \"tcp://localhost:1317\"#address = \"tcp://localhost:$API_PORT\"#" \
           -e "s#^address = \"localhost:9090\"#address = \"localhost:$GRPC_PORT\"#" "$H/config/app.toml"
# The CLI on this home talks to this node (it matters only with a PORT_OFFSET, but it is always
# right): everything else stays gaiad's default.
printf 'chain-id = "%s"\nkeyring-backend = "test"\nnode = "tcp://127.0.0.1:%s"\nbroadcast-mode = "sync"\n' \
  "$CHAIN_ID" "$RPC_PORT" > "$H/config/client.toml"

$GAIAD start --home "$H" > "$H/gaiad.log" 2>&1 &
echo $! > "$H/gaiad.pid"

for _ in $(seq 60); do
  h=$($GAIAD status --home "$H" 2>&1 | jq -r '.sync_info.latest_block_height // 0' 2>/dev/null || echo 0)
  [[ "$h" -ge 2 ]] 2>/dev/null && { echo "localnet up: chain $CHAIN_ID, height $h, home $H, rpc :$RPC_PORT rest :$API_PORT grpc :$GRPC_PORT"; exit 0; }
  sleep 1
done
echo "chain did not start; see $H/gaiad.log" >&2; tail -20 "$H/gaiad.log" >&2; exit 1
