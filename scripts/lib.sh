# Shared helpers for scripts/e2e.sh (source it; needs LOCALNET_HOME).
GAIAD=${GAIAD:-gaiad}
H=${LOCALNET_HOME:-$PWD/.localnet}
CHAIN_ID=${CHAIN_ID:-hatom-local-1}
ART=${ARTIFACTS:-artifacts}
# The node's REST (LCD) on this machine; PORT_OFFSET follows scripts/localnet.sh's, so a chain
# running beside the usual one is read, never the usual one.
REST=${REST:-http://localhost:$((1317 + ${PORT_OFFSET:-0}))}
KR=(--keyring-backend test --home "$H")
TXF=(--chain-id "$CHAIN_ID" --gas auto --gas-adjustment 1.6 --gas-prices 0.005uatom -y -o json)

G() { "$GAIAD" "$@"; }
q() { G query "$@" --home "$H" -o json; }
addr() { G keys show "$1" -a "${KR[@]}"; }
pass() { printf '  \033[32mPASS\033[0m %s\n' "$*"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$*"; exit 1; }
step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
height() { G status --home "$H" 2>&1 | jq -r .sync_info.latest_block_height; }
# wait_until <unix seconds>: until the chain's block time has passed it (it can lag the clock).
block_time() { python3 -c "import sys,datetime; print(int(datetime.datetime.fromisoformat(sys.argv[1][:19]).replace(tzinfo=datetime.timezone.utc).timestamp()))" "$(G status --home "$H" 2>&1 | jq -r .sync_info.latest_block_time)"; }
wait_until() { while (( $(block_time) < $1 )); do sleep 1; done; }
wait_blocks() { local t=$(( $(height) + ${1:-1} )); while [[ $(height) -lt $t ]]; do sleep 0.3; done; }

LAST_ERR=""
# tx <from> <gaiad tx args...>: prints the committed tx JSON; returns 1 (error in LAST_ERR, and on
# stderr: LAST_ERR doesn't leave a $(tx ...) subshell) on failure.
tx() { _tx "$@" || { echo "  tx error: ${LAST_ERR:0:400}" >&2; return 1; }; }
_tx() {
  local from=$1; shift
  local out hash res err
  err=$(mktemp)
  if ! out=$(G tx "$@" --from "$from" "${KR[@]}" "${TXF[@]}" 2>"$err"); then
    LAST_ERR=$(cat "$err"); rm -f "$err"; return 1
  fi
  rm -f "$err"
  hash=$(jq -r .txhash <<<"$out" 2>/dev/null) || { LAST_ERR=$out; return 1; }
  [[ $(jq -r .code <<<"$out") == 0 ]] || { LAST_ERR=$(jq -r .raw_log <<<"$out"); return 1; }
  for _ in $(seq 40); do res=$(q tx "$hash" 2>/dev/null) && break; sleep 0.3; done
  [[ -n "${res:-}" ]] || { LAST_ERR="tx $hash not found"; return 1; }
  [[ $(jq -r .code <<<"$res") == 0 ]] || { LAST_ERR=$(jq -r .raw_log <<<"$res"); return 1; }
  echo "$res"
}
# expect_fail <pattern> <tx args...>
expect_fail() {
  local pat=$1; shift
  if _tx "$@" >/dev/null; then fail "expected failure ($pat) but tx succeeded"; fi
  grep -qi -- "$pat" <<<"$LAST_ERR" || fail "expected '$pat', got: $LAST_ERR"
}
exec_wasm() { local from=$1 contract=$2 msg=$3; shift 3; tx "$from" wasm execute "$contract" "$msg" "$@"; }
smart() { q wasm contract-state smart "$1" "$2" | jq .data; }
# wasm_raw <contract> <key>: a storage item, read raw (its JSON; empty when absent).
wasm_raw() { q wasm contract-state raw "$1" "$(printf '%s' "$2" | xxd -p)" | jq -r '.data // empty' | base64 -d; }
attr() { jq -r --arg t "$2" --arg k "$3" '[.events[] | select(.type==$t) | .attributes[] | select(.key==$k) | .value]' <<<"$1"; }
wattr() { attr "$1" wasm "$2"; }
balance() { q bank balance "$1" "$2" | jq -r .balance.amount; }
delegation() { q staking delegation "$1" "$2" 2>/dev/null | jq -r '.delegation_response.balance.amount // "0"' || echo 0; }
lsm_balances() { q bank balances "$1" | jq -r '[.balances[] | select(.denom | test("valoper1[a-z0-9]+/[0-9]+$"))] | length'; }
rate() { smart "$1" '{"state":{}}' | jq -r .exchange_rate; }
# The node is the only validator that signs: v2 and v3 have no node. If their power reaches 1/3 the
# chain halts (basket seeding and e2e runs keep adding stake to them), so keep the node at >= 3/4:
# the val key delegates the difference to it.
keep_node_majority() {
  local node_v vals node others
  node_v=$(G keys show val --bech val -a "${KR[@]}")
  vals=$(q staking validators)
  node=$(jq -r --arg v "$node_v" '[.validators[] | select(.operator_address == $v) | .tokens | tonumber] | add // 0 | floor' <<<"$vals")
  others=$(jq -r --arg v "$node_v" '[.validators[] | select(.operator_address != $v and .status == "BOND_STATUS_BONDED") | .tokens | tonumber] | add // 0 | floor' <<<"$vals")
  if (( node < 3 * others )); then
    tx val staking delegate "$node_v" $(( 3 * others - node + 1000000 ))uatom >/dev/null || fail "keep the node at 3/4 of the power"
  fi
}
# Two extra validators with tiny stake and no node, for multi-validator baskets.
ensure_extra_validators() {
  for k in v2 v3; do
    if ! q staking validator "$(G keys show $k --bech val -a "${KR[@]}")" >/dev/null 2>&1; then
      PK=$(python3 -c "import os,base64;print(base64.b64encode(os.urandom(32)).decode())")
      cat > "$H/$k.json" <<EOF
{"pubkey":{"@type":"/cosmos.crypto.ed25519.PubKey","key":"$PK"},"amount":"1000000uatom","moniker":"$k",
 "commission-rate":"0.05","commission-max-rate":"0.20","commission-max-change-rate":"0.01","min-self-delegation":"1"}
EOF
      tx $k staking create-validator "$H/$k.json" >/dev/null || fail "create validator $k: $LAST_ERR"
    fi
  done
}
basket() { jq -nc --arg a "$1" --argjson wa "$2" --arg b "$3" --argjson wb "$4" --arg c "${5:-}" --argjson wc "${6:-0}" \
  '[{validator:$a,weight_bps:$wa},{validator:$b,weight_bps:$wb}] + (if $c=="" then [] else [{validator:$c,weight_bps:$wc}] end)'; }
# wasm_admin <contract>: its wasm admin (empty: none); code_of <contract>: its code id.
wasm_admin() { q wasm contract "$1" | jq -r '.contract_info.admin // ""'; }
code_of() { q wasm contract "$1" | jq -r .contract_info.code_id; }
rate_ge() { python3 -c "import sys; from decimal import Decimal as D; sys.exit(0 if D('$1') >= D('$2') else 1)"; }
GAS_REPORT=""
# gas <what> <tx json>: one line of the gas report.
gas() { GAS_REPORT+=$(printf '%-44s %10s\n' "$1" "$(jq -r .gas_used <<<"$2")")$'\n'; }
