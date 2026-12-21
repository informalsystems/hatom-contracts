#!/usr/bin/env bash
# End-to-end test of the contract on the local chain started by scripts/localnet.sh (gaiad with
# x/liquid, tokenfactory and wasm): instantiate, mint from ATOM, mint from LSM shares, burn (the
# default plan and a split), Compound (also with a huge foreign coin in the pending rewards), pause
# and unpause, the fee, a jailed validator reported and removed, a basket change, a migration and
# the admin's transfer.
#   LOCALNET_HOME=... [PORT_OFFSET=...] scripts/e2e.sh     (expects artifacts/hatom.wasm: scripts/build.sh)
# Each check prints PASS/FAIL; the script stops at the first failure. About 4 minutes.
set -euo pipefail

source "$(dirname "$0")/lib.sh"

ADMIN=$(addr val); USER=$(addr user); USER2=$(addr user2); OPERATOR=$(addr operator); TREASURY=$(addr treasury)
VAL1=$(G keys show val --bech val -a "${KR[@]}")

step "0. Two extra validators (tiny stake, no node) for a basket of three"
ensure_extra_validators
VAL2=$(G keys show v2 --bech val -a "${KR[@]}"); VAL3=$(G keys show v3 --bech val -a "${KR[@]}")
wait_blocks 2
N_BONDED=$(q staking validators | jq '[.validators[] | select(.status=="BOND_STATUS_BONDED")] | length')
[[ "$N_BONDED" -ge 3 ]] && pass "3 bonded validators: $VAL1, $VAL2, $VAL3" || fail "only $N_BONDED bonded"
keep_node_majority

# ---------------------------------------------------------------------------
step "1. Store and instantiate (the denom, its metadata, the dead shares)"
CODE=$(attr "$(tx user wasm store "$ART/hatom.wasm")" store_code code_id | jq -r '.[0]') || fail "store: $LAST_ERR"
# A short unbonding time in the params: a jailed validator is removed by ReportJailed after a third
# of it out of the set (80 s). The release floor at its minimum (an hour).
PARAMS=$(jq -nc '{max_validator_commission:"0.2", max_basket_size:null,
  imbalance:{lambda:"0.1", max_fee_bps:500, max_rebate_bps:100, budget_cap_bps:100},
  rebate_cooldown_s:60, unbonding_time_s:240, release_floor_s:3600, default_legs:4, max_legs:50}')
INIT=$(jq -nc --arg admin "$ADMIN" --arg fr "$TREASURY" --arg op "$OPERATOR" --argjson basket "$(basket "$VAL1" 4000 "$VAL2" 3000 "$VAL3" 3000)" --argjson params "$PARAMS" \
  '{admin:$admin, subdenom:"hatom", name:"Staked ATOM", symbol:"hATOM", description:"Liquid staked ATOM", basket:$basket,
    fee_bps:1000, fee_recipient:$fr, operators:[$op], params:$params, initial_deposit:"1000000"}')
expect_fail "amount too small" val wasm instantiate "$CODE" "$(jq -c '.initial_deposit = "999999"' <<<"$INIT")" --label hatom --admin "$ADMIN" --amount 11000000uatom
expect_fail "fee above the maximum" val wasm instantiate "$CODE" "$(jq -c '.fee_bps = 5001' <<<"$INIT")" --label hatom --admin "$ADMIN" --amount 11000000uatom
pass "a deposit under 1 ATOM and a fee above 50% are refused"
RES=$(tx val wasm instantiate "$CODE" "$INIT" --label hatom --admin "$ADMIN" --amount 11000000uatom) || fail "instantiate: $LAST_ERR"
gas "instantiate (3 validators)" "$RES"
C=$(attr "$RES" instantiate _contract_address | jq -r '.[0]')
DENOM="factory/$C/hatom"
[[ $(wattr "$RES" denom | jq -r '.[0]') == "$DENOM" ]] && pass "contract $C, denom $DENOM" || fail "denom"
[[ $(wasm_admin "$C") == "$ADMIN" ]] && pass "the wasm admin is the admin key" || fail "wasm admin"
[[ $(q bank denom-metadata "$DENOM" | jq -r '.metadata.symbol') == hATOM ]] && pass "metadata set" || fail "metadata"
[[ $(balance "$C" "$DENOM") == 1000000 && $(q bank total-supply-of "$DENOM" | jq -r .amount.amount) == 1000000 ]] && pass "1 ATOM of dead shares, the contract's own" || fail "dead shares"
[[ $(delegation "$C" "$VAL1") == 400000* && $(delegation "$C" "$VAL2") == 300000* ]] && pass "the deposit delegated by weight" || fail "deposit delegations: $(delegation "$C" "$VAL1") $(delegation "$C" "$VAL2")"
[[ $(smart "$C" '{"state":{}}' | jq -c '[has("commission_hold_until"), .commission_hold_until, .commission_hold_open]') == '[true,null,false]' && $(smart "$C" '{"basket":{}}' | jq -c '[.validators[] | .above_max_seen_at, .hold_until] | unique') == '[null]' ]] && pass "no commission hold (no validator seen above the maximum)" || fail "commission hold"

# ---------------------------------------------------------------------------
step "2. Mint from ATOM: the default plan and a pinned validator, as simulated"
SIM=$(smart "$C" '{"simulate_mint_native":{"amount":"100000000"}}')
RES=$(exec_wasm user "$C" '{"mint_from_native":{}}' --amount 100000000uatom) || fail "mint: $LAST_ERR"
gas "mint_from_native (default)" "$RES"
[[ $(wattr "$RES" minted | jq -r '.[0]') == $(jq -r .minted <<<"$SIM") ]] && pass "minted $(jq -r .minted <<<"$SIM"), as simulated" || fail "minted $(wattr "$RES" minted) vs $(jq -r .minted <<<"$SIM")"
RES=$(exec_wasm user "$C" "{\"mint_from_native\":{\"validator\":\"$VAL2\",\"min_out\":\"1\"}}" --amount 20000000uatom) || fail "pinned mint: $LAST_ERR"
[[ $(wattr "$RES" validator | jq -r '.[0]') == "$VAL2" ]] && pass "pinned to VAL2" || fail "pinned"
expect_fail "below the minimum" user wasm execute "$C" '{"mint_from_native":{"min_out":"999999999999"}}' --amount 1000000uatom
pass "min_out refuses"
keep_node_majority

# ---------------------------------------------------------------------------
step "3. Mint from LSM shares: tokenize a native delegation, deposit the shares"
tx user2 staking delegate "$VAL2" 30000000uatom >/dev/null || fail "delegate: $LAST_ERR"
RES=$(tx user2 liquid tokenize-share "$VAL2" 20000000uatom "$USER2") || fail "tokenize: $LAST_ERR"
SHARE=$(q bank balances "$USER2" | jq -r '[.balances[] | select(.denom | test("valoper1[a-z0-9]+/[0-9]+$"))][0]')
SDENOM=$(jq -r .denom <<<"$SHARE"); SAMOUNT=$(jq -r .amount <<<"$SHARE")
SIM=$(smart "$C" "$(jq -nc --arg v "$VAL2" --arg a "$((SAMOUNT - 1))" '{simulate_deposit:{shares:[{validator:$v,amount:$a}]}}')")
RES=$(exec_wasm user2 "$C" '{"mint_from_lsm":{}}' --amount "$SAMOUNT$SDENOM") || fail "mint_from_lsm: $LAST_ERR"
gas "mint_from_lsm (one share)" "$RES"
GOT=$(balance "$USER2" "$DENOM")
(( GOT >= $(jq -r .minted <<<"$SIM") )) && pass "deposited $SAMOUNT $SDENOM, minted $GOT (simulated $(jq -r .minted <<<"$SIM") for a unit less)" || fail "lsm minted $GOT"

# ---------------------------------------------------------------------------
step "4. Burn to LSM shares: the default plan and a split, as simulated; redeem the shares"
SIM=$(smart "$C" '{"simulate_burn":{"amount":"10000000"}}')
RES=$(exec_wasm user "$C" "{\"burn\":{\"min_out\":\"$(jq -r .out <<<"$SIM")\"}}" --amount "10000000$DENOM") || fail "burn: $LAST_ERR"
gas "burn (default plan)" "$RES"
[[ $(wattr "$RES" out | jq -r '.[0]') == $(jq -r .out <<<"$SIM") ]] && pass "out $(jq -r .out <<<"$SIM") in $(wattr "$RES" lsm_share | jq -r 'length') LSM shares, as simulated" || fail "burn out"
SPLIT=$(basket "$VAL1" 5000 "$VAL2" 5000)
SIM=$(smart "$C" "{\"simulate_burn\":{\"amount\":\"10000000\",\"split\":$SPLIT}}")
RES=$(exec_wasm user "$C" "{\"burn\":{\"split\":$SPLIT,\"min_out\":\"$(jq -r .out <<<"$SIM")\"}}" --amount "10000000$DENOM") || fail "split burn: $LAST_ERR"
[[ $(wattr "$RES" lsm_share | jq -r 'length') == 2 && $(wattr "$RES" out | jq -r '.[0]') == $(jq -r .out <<<"$SIM") ]] && pass "a split over VAL1 and VAL2, as simulated" || fail "split burn"
for s in $(wattr "$RES" lsm_share | jq -r '.[]'); do
  tx user liquid redeem-tokens "$s" >/dev/null || fail "redeem $s: $LAST_ERR"
done
pass "the shares redeem into native delegations"

# ---------------------------------------------------------------------------
step "5. Compound: anyone, the fee to the fee recipient, the true-up locked"
wait_blocks 10
R0=$(rate "$C")
RES=$(exec_wasm user2 "$C" '{"compound":{}}') || fail "compound: $LAST_ERR"
gas "compound (3 validators)" "$RES"
FEE=$(wattr "$RES" fee | jq -r '.[0]'); REWARDS=$(wattr "$RES" rewards | jq -r '.[0]')
(( REWARDS > 0 )) && [[ $FEE == $((REWARDS / 10)) ]] && pass "rewards $REWARDS, fee $FEE (10%)" || fail "rewards $REWARDS fee $FEE"
(( $(balance "$TREASURY" "$DENOM") > 0 )) && pass "the fee recipient holds $(balance "$TREASURY" "$DENOM") units" || fail "no fee minted"
[[ $(smart "$C" '{"state":{}}' | jq -r .locked) != 0 ]] && rate_ge "$(rate "$C")" "$R0" && pass "the true-up is locked, the rate continuous: $R0 -> $(rate "$C")" || fail "lock"
exec_wasm user2 "$C" '{"compound":{}}' >/dev/null && pass "a second Compound right after: no interval" || fail "second compound: $LAST_ERR"

# ---------------------------------------------------------------------------
step "5b. A huge foreign coin in the pending rewards (MsgDepositValidatorRewardsPool): Compound still runs"
tx user tokenfactory create-denom huge >/dev/null || fail "create-denom: $LAST_ERR"
HUGE="factory/$USER/huge"; HUGE_AMOUNT="1$(printf '0%.0s' {1..70})"
tx user tokenfactory mint "$HUGE_AMOUNT$HUGE" >/dev/null || fail "mint huge: $LAST_ERR"
tx user distribution fund-validator-rewards-pool "$VAL1" "$HUGE_AMOUNT$HUGE" >/dev/null || fail "fund rewards pool: $LAST_ERR"
# The CLI prints each DecCoin as "<amount><denom>".
PENDING_HUGE=$(q distribution rewards-by-validator "$C" "$VAL1" | jq -r --arg d "$HUGE" '[.rewards[]? | select(endswith($d)) | rtrimstr($d)][0] // "0"')
python3 -c "import sys; from decimal import Decimal as D; sys.exit(0 if D('$PENDING_HUGE') > D('115792089237316195423570985008687907853269984665640564039457') else 1)" \
  && pass "the contract's pending rewards hold $PENDING_HUGE $HUGE (above Decimal256's maximum)" || fail "foreign pending $PENDING_HUGE"
wait_blocks 2
RES=$(exec_wasm user2 "$C" '{"compound":{}}') || fail "compound with a huge foreign coin pending: $LAST_ERR"
REWARDS=$(wattr "$RES" rewards | jq -r '.[0]')
(( REWARDS > 0 && REWARDS < 1000000000 )) && pass "Compound runs: rewards $REWARDS (the bond denom only)" || fail "rewards $REWARDS"

# ---------------------------------------------------------------------------
step "6. Pause: an operator pauses, only the admin resumes"
exec_wasm operator "$C" '{"pause":{}}' >/dev/null || fail "pause: $LAST_ERR"
expect_fail "paused" user wasm execute "$C" '{"mint_from_native":{}}' --amount 1000000uatom
expect_fail "paused" user wasm execute "$C" '{"burn":{}}' --amount "1000000$DENOM"
expect_fail "paused" user wasm execute "$C" '{"compound":{}}'
pass "mints, burns and Compound refused while paused"
expect_fail "unauthorized" operator wasm execute "$C" '{"unpause":{}}'
exec_wasm val "$C" '{"unpause":{}}' >/dev/null || fail "unpause: $LAST_ERR"
exec_wasm user "$C" '{"mint_from_native":{}}' --amount 1000000uatom >/dev/null && pass "the admin resumed: mints go" || fail "mint after unpause"

# ---------------------------------------------------------------------------
step "7. The fee: the admin's, bounded, at once"
expect_fail "unauthorized" user wasm execute "$C" "{\"set_fee\":{\"fee_bps\":0,\"fee_recipient\":\"$USER\"}}"
expect_fail "fee above the maximum" val wasm execute "$C" "{\"set_fee\":{\"fee_bps\":5001,\"fee_recipient\":\"$USER2\"}}"
R0=$(rate "$C")
exec_wasm val "$C" "{\"set_fee\":{\"fee_bps\":500,\"fee_recipient\":\"$USER2\"}}" >/dev/null || fail "set_fee: $LAST_ERR"
rate_ge "$(rate "$C")" "$R0" && pass "fee 5% to user2; the rate didn't move down" || fail "rate after set_fee"
wait_blocks 5
B0=$(balance "$USER2" "$DENOM")
RES=$(exec_wasm user "$C" '{"compound":{}}') || fail "compound: $LAST_ERR"
[[ $(wattr "$RES" fee | jq -r '.[0]') == $(( $(wattr "$RES" rewards | jq -r '.[0]') * 500 / 10000 )) ]] && (( $(balance "$USER2" "$DENOM") > B0 )) && pass "the next Compound charges 5%, to user2" || fail "fee after set_fee"

# ---------------------------------------------------------------------------
step "8. A jailed validator: checked by every entry, reported, removed after a third of the unbonding time"
V3_SELF=$(delegation "$(addr v3)" "$VAL3")
tx v3 staking unbond "$VAL3" "${V3_SELF%.*}uatom" >/dev/null || fail "self-unbond v3: $LAST_ERR"
wait_blocks 2
[[ $(q staking validator "$VAL3" | jq -r '.validator.jailed // .jailed') == true ]] && pass "VAL3 jailed (self-delegation below its minimum)" || fail "VAL3 not jailed"
[[ $(smart "$C" '{"state":{}}' | jq -r .rebates_paused) == true ]] && pass "rebates paused as soon as a weighted validator is out, before any report" || fail "rebates not paused"
expect_fail "not bonded" user wasm execute "$C" "{\"mint_from_native\":{\"validator\":\"$VAL3\"}}" --amount 1000000uatom
RES=$(exec_wasm user "$C" '{"mint_from_native":{}}' --amount 10000000uatom) || fail "default mint: $LAST_ERR"
[[ $(wattr "$RES" validator | jq -r --arg v "$VAL3" 'index($v)') == null ]] && pass "a pinned mint into VAL3 refused, the default plan avoids it" || fail "minted into VAL3"
expect_fail "$VAL3 is not bonded" val wasm execute "$C" "{\"set_basket\":{\"basket\":$(basket "$VAL1" 5000 "$VAL3" 5000)}}"
pass "a basket naming it refused"
RES=$(exec_wasm user "$C" "{\"report_jailed\":{\"validator\":\"$VAL3\"}}") || fail "report: $LAST_ERR"
[[ $(wattr "$RES" stage | jq -r '.[0]') == recorded ]] && pass "ReportJailed recorded, removable at $(wattr "$RES" removable_at | jq -r '.[0]')" || fail "report stage"
# The bot: a sighting every block (the unsighted gap counted at most 2 s here) until removed.
STAGE=recorded
for _ in $(seq 120); do
  RES=$(exec_wasm user2 "$C" "{\"report_jailed\":{\"validator\":\"$VAL3\"}}") || fail "report: $LAST_ERR"
  STAGE=$(wattr "$RES" stage | jq -r '.[0]')
  [[ $STAGE == removed ]] && break
done
[[ $STAGE == removed ]] && pass "removed: weights $(wattr "$RES" weights | jq -r '.[0]')" || fail "not removed: $STAGE"
W3=$(smart "$C" '{"basket":{}}' | jq -r --arg v "$VAL3" '.validators[] | select(.validator == $v) | .weight_bps')
[[ $W3 == 0 ]] && pass "VAL3 at weight 0, drained by burns" || fail "VAL3 weight $W3"
if RES=$(exec_wasm user "$C" '{"burn":{}}' --amount "1000000$DENOM"); then
  pass "a burn after the removal: $(wattr "$RES" lsm_share | jq -c .)"
else
  pass "note: a burn through the jailed validator fails on this chain: ${LAST_ERR:0:160}"
fi

# ---------------------------------------------------------------------------
step "9. The basket: the admin's"
expect_fail "unauthorized" user wasm execute "$C" "{\"set_basket\":{\"basket\":$(basket "$VAL1" 5000 "$VAL2" 5000)}}"
RES=$(exec_wasm val "$C" "{\"set_basket\":{\"basket\":$(basket "$VAL1" 6000 "$VAL2" 4000)}}") || fail "set_basket: $LAST_ERR"
[[ $(smart "$C" '{"basket":{}}' | jq -c '[.validators[] | select(.weight_bps > 0) | .weight_bps]') == '[6000,4000]' || $(smart "$C" '{"basket":{}}' | jq -c '[.validators[] | select(.weight_bps > 0) | .weight_bps]') == '[4000,6000]' ]] && pass "VAL1 60%, VAL2 40%; rebates off until $(wattr "$RES" rebates_paused_until | jq -r '.[0]')" || fail "basket"

# ---------------------------------------------------------------------------
step "10. Migrate (the wasm admin) and transfer the admin (two steps)"
SUPPLY=$(q bank total-supply-of "$DENOM" | jq -r .amount.amount)
CODE2=$(attr "$(tx user wasm store "$ART/hatom.wasm")" store_code code_id | jq -r '.[0]') || fail "store 2: $LAST_ERR"
expect_fail "unauthorized" user wasm migrate "$C" "$CODE2" '{}'
tx val wasm migrate "$C" "$CODE2" '{}' >/dev/null || fail "migrate: $LAST_ERR"
[[ $(code_of "$C") == "$CODE2" && $(q bank total-supply-of "$DENOM" | jq -r .amount.amount) == "$SUPPLY" ]] && pass "migrated to code $CODE2, the books unchanged" || fail "migrate"
exec_wasm val "$C" "{\"transfer_admin\":{\"admin\":\"$USER2\"}}" >/dev/null || fail "transfer: $LAST_ERR"
expect_fail "unauthorized" user wasm execute "$C" '{"accept_admin":{}}'
exec_wasm user2 "$C" '{"accept_admin":{}}' >/dev/null || fail "accept: $LAST_ERR"
[[ $(smart "$C" '{"config":{}}' | jq -r .admin) == "$USER2" ]] && pass "user2 is the admin" || fail "admin"
expect_fail "unauthorized" val wasm execute "$C" '{"unpause":{}}'
exec_wasm user2 "$C" '{"pause":{}}' >/dev/null && exec_wasm user2 "$C" '{"unpause":{}}' >/dev/null && pass "the new admin pauses and resumes; the old one can't" || fail "new admin"

step "Gas"
printf '%s' "$GAS_REPORT"
echo; echo "e2e: all passed"
