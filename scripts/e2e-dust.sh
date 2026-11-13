#!/usr/bin/env bash
# End-to-end test of the rounding dust on a validator whose tokens/shares ratio is not 1, on a
# throwaway local chain of its own (scripts/localnet.sh, with a short downtime window): VAL2 (no
# node) is slashed for downtime, outsiders unbond from it, and each unbond leaves up to 1 uatom in
# it, shared by its delegators. The contract's share rises between its operations by more than
# AssertInvariants' rounding tolerance; Compound, a mint and a burn each accept it at their start
# (`drift_validator`, `drift_amount`) and succeed. The gas of each, with the drift and without.
#   [LOCALNET_HOME=...] [PORT_OFFSET=...] scripts/e2e-dust.sh   (expects artifacts/hatom.wasm)
# The chain is stopped at the end. About 3 minutes.
set -euo pipefail
cd "$(dirname "$0")/.."

export LOCALNET_HOME=${LOCALNET_HOME:-$PWD/.localnet-dust}
# A validator missing 15 of the last 30 blocks is slashed 5% and jailed.
export LOCALNET_GENESIS='.app_state.slashing.params.signed_blocks_window = "30"
  | .app_state.slashing.params.min_signed_per_window = "0.500000000000000000"
  | .app_state.slashing.params.slash_fraction_downtime = "0.050000000000000000"'
scripts/localnet.sh
trap 'kill "$(cat "$LOCALNET_HOME/gaiad.pid")" 2>/dev/null || true' EXIT

source scripts/lib.sh

ADMIN=$(addr val); TREASURY=$(addr treasury); OPERATOR=$(addr operator)
VAL1=$(G keys show val --bech val -a "${KR[@]}")
# books <contract> <validator>: its delegation on the chain and the contract's books for it.
books() { smart "$1" '{"basket":{}}' | jq -r --arg v "$2" '.validators[] | select(.validator == $v) | "\(.delegated) \(.expected)"'; }
# drift <contract> <validator>: the delegation minus the books.
drift() { local b; b=$(books "$1" "$2"); echo $(( ${b% *} - ${b#* } )); }

# ---------------------------------------------------------------------------
step "1. The code stored, then VAL2 (no node: it misses every block) and the contract at once"
CODE=$(attr "$(tx user wasm store "$ART/hatom.wasm")" store_code code_id | jq -r '.[0]') || fail "store: $LAST_ERR"
ensure_extra_validators
VAL2=$(G keys show v2 --bech val -a "${KR[@]}")
wait_blocks 1
keep_node_majority
PARAMS=$(jq -nc '{max_validator_commission:"0.2", max_basket_size:null,
  imbalance:{lambda:"0.1", max_fee_bps:500, max_rebate_bps:100, budget_cap_bps:100},
  rebate_cooldown_s:60, unbonding_time_s:600, release_floor_s:3600, default_legs:4, max_legs:50}')
INIT=$(jq -nc --arg admin "$ADMIN" --arg fr "$TREASURY" --arg op "$OPERATOR" --argjson basket "$(basket "$VAL1" 5000 "$VAL2" 5000)" --argjson params "$PARAMS" \
  '{admin:$admin, subdenom:"hatom", name:"Staked ATOM", symbol:"hATOM", description:"Liquid staked ATOM", basket:$basket,
    fee_bps:1000, fee_recipient:$fr, operators:[$op], params:$params, initial_deposit:"1000000"}')
RES=$(tx val wasm instantiate "$CODE" "$INIT" --label hatom --admin "$ADMIN" --amount 11000000uatom) || fail "instantiate: $LAST_ERR"
C=$(attr "$RES" instantiate _contract_address | jq -r '.[0]')
DENOM="factory/$C/hatom"
# Most of VAL2's shares are the contract's, so most of the dust is.
exec_wasm user "$C" "{\"mint_from_native\":{\"validator\":\"$VAL2\"}}" --amount 20000000uatom >/dev/null || fail "mint into VAL2: $LAST_ERR"
exec_wasm user "$C" "{\"mint_from_native\":{\"validator\":\"$VAL1\"}}" --amount 20000000uatom >/dev/null || fail "mint into VAL1: $LAST_ERR"
pass "contract $C over VAL1 and VAL2 (VAL2: $(books "$C" "$VAL2"))"

# ---------------------------------------------------------------------------
step "2. VAL2 slashed for downtime: its tokens/shares ratio is no longer 1"
for _ in $(seq 120); do
  [[ $(q staking validator "$VAL2" | jq -r '.validator.jailed // .jailed') == true ]] && break
  sleep 1
done
V=$(q staking validator "$VAL2" | jq -c '.validator // .')
[[ $(jq -r .jailed <<<"$V") == true ]] || fail "VAL2 not jailed"
python3 -c "import sys; from decimal import Decimal as D; sys.exit(0 if D('$(jq -r .tokens <<<"$V")') != D('$(jq -r .delegator_shares <<<"$V")') else 1)" \
  && pass "VAL2 jailed and slashed: tokens $(jq -r .tokens <<<"$V"), shares $(jq -r .delegator_shares <<<"$V")" || fail "VAL2 not slashed"
# The books still show the delegation before the slash: the next operation reports it.
RES=$(exec_wasm user "$C" '{"compound":{}}') || fail "compound after the slash: $LAST_ERR"
[[ $(wattr "$RES" slashed_validator | jq -r '.[0]') == "$VAL2" ]] && pass "the slash reported at the next operation's start: $(wattr "$RES" slashed_amount | jq -r '.[0]') uatom" || fail "slash not reported"
OUTSIDERS=(user2 operator treasury v3)
for o in "${OUTSIDERS[@]}"; do tx "$o" staking delegate "$VAL2" 1000000uatom >/dev/null || fail "delegate $o: $LAST_ERR"; done
pass "four outsiders delegate 1 ATOM each to VAL2"

# dust: outsiders unbond odd amounts from VAL2 (7 unbonding entries each at most) until the
# contract's delegation is more than 2 above its books.
UNBONDS=0
dust() {
  while (( $(drift "$C" "$VAL2") <= 2 )); do
    (( UNBONDS < 28 )) || fail "no dust above 2 after $UNBONDS unbonds"
    tx "${OUTSIDERS[$((UNBONDS / 7))]}" staking unbond "$VAL2" "$((12345 + UNBONDS))uatom" >/dev/null || fail "unbond: $LAST_ERR"
    UNBONDS=$((UNBONDS + 1))
  done
  DRIFT=$(drift "$C" "$VAL2")
}
withdrawals() { attr "$1" withdraw_rewards validator | jq length; }
# check <what> <tx json>: the drift reported at the operation's start, the books re-synced.
check() {
  [[ $(wattr "$2" drift_validator | jq -r '.[0]') == "$VAL2" && $(wattr "$2" drift_amount | jq -r '.[0]') == "$DRIFT" ]] \
    && [[ $(drift "$C" "$VAL2") == 0 ]] && pass "$1 succeeds over $DRIFT uatom of dust (after $UNBONDS unbonds), reported, the books re-synced" \
    || fail "$1: drift $(wattr "$2" drift_amount) of $DRIFT, books $(books "$C" "$VAL2")"
}

# ---------------------------------------------------------------------------
step "3. Compound, a mint and a burn, each over dust above the tolerance"
dust
R0=$(rate "$C")
RES=$(exec_wasm user2 "$C" '{"compound":{}}') || fail "compound over the dust: $LAST_ERR"
check "Compound" "$RES"; gas "compound (dust on 1 validator, $(withdrawals "$RES") claims)" "$RES"
wait_blocks 10
RES=$(exec_wasm user2 "$C" '{"compound":{}}') || fail "compound: $LAST_ERR"
gas "compound (no dust, $(withdrawals "$RES") claims)" "$RES"

dust
RES=$(exec_wasm user "$C" "{\"mint_from_native\":{\"validator\":\"$VAL1\"}}" --amount 5000000uatom) || fail "mint over the dust: $LAST_ERR"
check "a mint" "$RES"; gas "mint_from_native (dust on 1 validator)" "$RES"
RES=$(exec_wasm user "$C" "{\"mint_from_native\":{\"validator\":\"$VAL1\"}}" --amount 5000000uatom) || fail "mint: $LAST_ERR"
gas "mint_from_native (no dust)" "$RES"

# VAL2 is jailed: the burns tokenize from VAL1.
SPLIT=$(jq -nc --arg v "$VAL1" '[{validator:$v, weight_bps:10000}]')
dust
RES=$(exec_wasm user "$C" "{\"burn\":{\"split\":$SPLIT}}" --amount "1000000$DENOM") || fail "burn over the dust: $LAST_ERR"
check "a burn" "$RES"; gas "burn (split, dust on 1 validator)" "$RES"
RES=$(exec_wasm user "$C" "{\"burn\":{\"split\":$SPLIT}}" --amount "1000000$DENOM") || fail "burn: $LAST_ERR"
gas "burn (split, no dust)" "$RES"
rate_ge "$(rate "$C")" "$R0" && pass "the rate never fell: $R0 -> $(rate "$C")" || fail "rate fell"

step "Gas"
printf '%s' "$GAS_REPORT"
echo; echo "e2e-dust: all passed"
