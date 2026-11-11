#!/usr/bin/env bash
# End-to-end test of the liquid gate on the local chain started by scripts/localnet.sh (gaiad v29:
# x/liquid, tokenfactory, wasm), with hATOM, the Inflow Cosmos Hub vault and its control center:
# the four trades against their quotes, Unwind (Compound, vault withdrawal, burn, the LSM redeems as
# hand-written `Any` messages), QueueNotEmpty, ProcessBatch (the undelegation replies, a follow-up
# batch, NotDue), a booked exit paid at maturity, WithdrawProfit and Sweep around the reserved ATOM.
#   GAIAD=/full/path/to/gaiad-v29 LOCALNET_HOME=... [PORT_OFFSET=...] scripts/e2e-gate.sh
# Expects artifacts/{hatom,liquid_gate}.wasm (scripts/build.sh) and the hydro vault and control
# center artifacts (VAULT_WASM, CC_WASM: vault_cosmoshub.wasm and control_center.wasm, hydro
# 8a61041). About 20 minutes (the chain's 600 s unbonding).
#
# E2E_GATE_LONG=1, on a chain started with UNBONDING_TIME=9000s MAX_ENTRIES=1: also a second
# ProcessBatch after `batch_interval_s` (7,920 s, its least within the bounds) while the first
# entries still unbond, so the chain's `max_entries` refuses the validators that have one (skipped)
# and a fresh validator is undelegated. About 2 h 45 min.
#
# GAIAD must be a real gaiad binary given by its full path: the guard below refuses an unset GAIAD,
# a script (a wrapper) and the `gaiad` on the PATH, and sends nothing to a node whose chain id is
# not the local one. Each check prints PASS/FAIL; the script stops at the first failure.
set -euo pipefail

refuse() { echo "e2e-gate: $*" >&2; exit 2; }
[[ -n "${GAIAD:-}" ]] || refuse "set GAIAD to the full path of a gaiad v29 binary (never the gaiad on the PATH)"
[[ "$GAIAD" == /* && -f "$GAIAD" && -x "$GAIAD" ]] || refuse "GAIAD must be the full path of an executable file: $GAIAD"
file -b "$GAIAD" | grep -Eq 'Mach-O|ELF' || refuse "GAIAD is not a binary (a wrapper script?): $GAIAD"
if on_path=$(command -v gaiad 2>/dev/null); then
  [[ $(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$on_path") != \
     $(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$GAIAD") ]] || refuse "GAIAD is the gaiad on the PATH"
fi
[[ $("$GAIAD" version 2>&1) == v29.* ]] || refuse "GAIAD is not gaiad v29: $("$GAIAD" version 2>&1)"
[[ -n "${LOCALNET_HOME:-}" && -f "$LOCALNET_HOME/config/client.toml" ]] || refuse "LOCALNET_HOME must be a home made by scripts/localnet.sh"
grep -Eq '^node = "tcp://127\.0\.0\.1:[0-9]+"$' "$LOCALNET_HOME/config/client.toml" || refuse "the home's client.toml does not point at a local node"

source "$(dirname "$0")/lib.sh"
[[ $(G status --home "$H" 2>&1 | jq -r .node_info.network) == "$CHAIN_ID" ]] || refuse "the node's chain id is not $CHAIN_ID"

VAULT_WASM=${VAULT_WASM:?the hydro vault_cosmoshub.wasm (hydro 8a61041)}
CC_WASM=${CC_WASM:?the hydro control_center.wasm (hydro 8a61041)}
LONG=${E2E_GATE_LONG:-0}
ATOM=1000000
MARGIN=60   # the gate's maturity margin (s)

ADMIN=$(addr val); USER=$(addr user); USER2=$(addr user2); OPERATOR=$(addr operator); TREASURY=$(addr treasury)
VAL1=$(G keys show val --bech val -a "${KR[@]}")
# Recipients that send no transaction: their balances move only by what the gate pays them.
for k in recv recv2 keeper; do G keys show $k "${KR[@]}" >/dev/null 2>&1 || G keys add $k "${KR[@]}" >/dev/null 2>&1; done
RECV=$(addr recv); RECV2=$(addr recv2); KEEPER=$(addr keeper)

# inv <tx json> <what>: the gate's final self-call ran (and passed, or the tx would have failed).
inv() { [[ $(jq --arg g "$GATE" '[.events[] | select(.type=="wasm") | select(any(.attributes[]; .key=="_contract_address" and .value==$g)) | select(any(.attributes[]; .key=="action" and .value=="assert_invariants"))] | length' <<<"$1") -ge 1 ]] \
  && pass "invariants self-call passed ($2)" || fail "no invariants self-call in $2"; }
gq() { smart "$GATE" "$1"; }
pos() { gq '{"position":{}}'; }
shares_of() { balance "$1" "$SHARES"; }
# ns <RFC 3339 time>: nanoseconds since the epoch.
ns() { python3 -c "import sys,datetime; t=sys.argv[1].rstrip('Z'); s,_,f=t.partition('.'); d=datetime.datetime.fromisoformat(s).replace(tzinfo=datetime.timezone.utc); print(int(d.timestamp())*10**9 + int((f+'000000000')[:9]))" "$1"; }
gate_delegations() { q staking delegations "$GATE" | jq -c '[.delegation_responses[] | {v: .delegation.validator_address, a: (.balance.amount | tonumber)} | select(.a > 0)]'; }

step "0. Validators: the node and two more, bonded"
ensure_extra_validators
VAL2=$(G keys show v2 --bech val -a "${KR[@]}"); VAL3=$(G keys show v3 --bech val -a "${KR[@]}")
wait_blocks 2
N_BONDED=$(q staking validators | jq '[.validators[] | select(.status=="BOND_STATUS_BONDED")] | length')
[[ "$N_BONDED" -ge 3 ]] && pass "$N_BONDED bonded validators" || fail "only $N_BONDED bonded"
keep_node_majority
# The unbonding time, in seconds (the CLI prints a Go duration: "10m0s", "2h30m0s").
UNBONDING=$(python3 -c "import re,sys; print(sum(float(n) * {'h': 3600, 'm': 60, 's': 1}[u] for n, u in re.findall(r'([0-9.]+)([hms])', sys.argv[1])).__int__())" "$(q staking params | jq -r '.params.unbonding_time')")
CHAIN_MAX_ENTRIES=$(q staking params | jq -r '.params.max_entries')
pass "chain $CHAIN_ID: unbonding_time ${UNBONDING}s, max_entries $CHAIN_MAX_ENTRIES"
if [[ $LONG == 1 ]]; then
  (( UNBONDING > 7920 + 600 && CHAIN_MAX_ENTRIES == 1 )) || fail "the long run needs a chain with UNBONDING_TIME > 8520s and MAX_ENTRIES=1"
fi

# ---------------------------------------------------------------------------
step "1. Deploy hATOM, the control center, the vault (deposit denom hATOM) and the gate"
CODE_H=$(attr "$(tx user wasm store "$ART/hatom.wasm")" store_code code_id | jq -r '.[0]') || fail "store hATOM: $LAST_ERR"
CODE_CC=$(attr "$(tx user wasm store "$CC_WASM")" store_code code_id | jq -r '.[0]') || fail "store control center: $LAST_ERR"
CODE_V=$(attr "$(tx user wasm store "$VAULT_WASM")" store_code code_id | jq -r '.[0]') || fail "store vault: $LAST_ERR"
RES=$(tx user wasm store "$ART/liquid_gate.wasm") || fail "store gate: $LAST_ERR"
gas "store liquid_gate.wasm" "$RES"
CODE_G=$(attr "$RES" store_code code_id | jq -r '.[0]')
pass "codes stored: hATOM $CODE_H, control center $CODE_CC, vault $CODE_V, gate $CODE_G"

HPARAMS=$(jq -nc '{max_validator_commission:"0.2", max_basket_size:null,
  imbalance:{lambda:"0.1", max_fee_bps:500, max_rebate_bps:100, budget_cap_bps:100},
  rebate_cooldown_s:60, unbonding_time_s:600, release_floor_s:3600, default_legs:4, max_legs:50}')
HINIT=$(jq -nc --arg admin "$ADMIN" --arg fr "$TREASURY" --arg op "$OPERATOR" --argjson basket "$(basket "$VAL1" 4000 "$VAL2" 3000 "$VAL3" 3000)" --argjson params "$HPARAMS" \
  '{admin:$admin, subdenom:"hatom", name:"Staked ATOM", symbol:"hATOM", description:"Liquid staked ATOM", basket:$basket,
    fee_bps:1000, fee_recipient:$fr, operators:[$op], params:$params, initial_deposit:"1000000"}')
RES=$(tx val wasm instantiate "$CODE_H" "$HINIT" --label hatom --admin "$ADMIN" --amount 11000000uatom) || fail "instantiate hATOM: $LAST_ERR"
HATOM=$(attr "$RES" instantiate _contract_address | jq -r '.[0]'); HDENOM="factory/$HATOM/hatom"

CCINIT=$(jq -nc --arg w "$ADMIN" '{deposit_cap:"1000000000000000", whitelist:[$w], subvaults:[], fee_config:null}')
RES=$(tx val wasm instantiate "$CODE_CC" "$CCINIT" --label control-center --admin "$ADMIN") || fail "instantiate control center: $LAST_ERR"
CC=$(attr "$RES" instantiate _contract_address | jq -r '.[0]')
# No token info provider in this run: hATOM counts 1:1 as the base token in the vault's pool value.
VINIT=$(jq -nc --arg d "$HDENOM" --arg cc "$CC" --arg w "$ADMIN" '{deposit_denom:$d, subdenom:"inflow_hatom",
  token_metadata:{exponent:6, display:"inflowhatom", name:"Inflow hATOM shares", description:"Inflow vault shares (hATOM)", symbol:"IHATOM", uri:null, uri_hash:null},
  control_center_contract:$cc, token_info_provider_contract:null, whitelist:[$w], max_withdrawals_per_user:10}')
RES=$(tx val wasm instantiate "$CODE_V" "$VINIT" --label vault --admin "$ADMIN" --amount 10000000uatom) || fail "instantiate vault: $LAST_ERR"
VAULT=$(attr "$RES" instantiate _contract_address | jq -r '.[0]')
exec_wasm val "$CC" "{\"add_subvault\":{\"address\":\"$VAULT\"}}" >/dev/null || fail "add_subvault: $LAST_ERR"
SHARES=$(smart "$VAULT" '{"config":{}}' | jq -r .config.vault_shares_denom)
[[ $(smart "$VAULT" '{"config":{}}' | jq -r .config.deposit_denom) == "$HDENOM" && $SHARES == factory/$VAULT/* ]] \
  && pass "vault $VAULT: deposit $HDENOM, shares $SHARES; control center $CC" || fail "vault config"

# The settings, within the bounds: the least unbonding_time_s (1 day) and the most max_entries
# (20) give the least batch_interval_s, 7,920 s; the chain's own unbonding is shorter here, and the
# maturities come from the undelegation replies.
SETTINGS=$(jq -nc '{buffer_target:"2000000000",
  exit_curve:[{f_bps:0,bps:300},{f_bps:5000,bps:100},{f_bps:10000,bps:50}], d_min_bps:50, d_book_min_bps:30,
  entry_curve:[{f_bps:0,bps:30},{f_bps:5000,bps:10},{f_bps:10000,bps:0}],
  unbonding_time_s:86400, max_entries:20, book_horizon_s:86400, max_slash_bps:510,
  exit_cap_tx:"1000000000", exit_cap_window:"10000000000", window_s:3600, inventory_cap:"100000000000",
  price_jump_bps:500, price_drift_bps_per_day:10, reset_tolerance_bps:50, batch_interval_s:7920,
  batch_target_min_bps:0, batch_target_max_bps:10000, burn_max_legs:5, unwind_max_fee_bps:500,
  undelegate_max_validators:10}')
GINIT=$(jq -nc --arg a "$ADMIN" --arg op "$OPERATOR" --arg k "$KEEPER" --arg pr "$TREASURY" --arg h "$HATOM" --arg v "$VAULT" --argjson s "$SETTINGS" \
  '{admin:$a, operators:[$op], keeper:$k, profit_recipient:$pr, hatom:$h, vault:$v, settings:$s}')
expect_fail "invalid config" val wasm instantiate "$CODE_G" "$(jq -c '.settings.batch_interval_s = 7919' <<<"$GINIT")" --label gate --admin "$ADMIN"
pass "batch_interval_s below unbonding_time_s / max_entries + 1 h refused"
RES=$(tx val wasm instantiate "$CODE_G" "$GINIT" --label liquid-gate --admin "$ADMIN") || fail "instantiate gate: $LAST_ERR"
gas "instantiate gate" "$RES"
GATE=$(attr "$RES" instantiate _contract_address | jq -r '.[0]')
CFG=$(gq '{"config":{}}')
[[ $(jq -r .hatom_denom <<<"$CFG") == "$HDENOM" && $(jq -r .share_denom <<<"$CFG") == "$SHARES" && $(jq -r .bond_denom <<<"$CFG") == uatom ]] \
  && pass "gate $GATE: hATOM denom, share denom and bond denom read at instantiate" || fail "gate config: $CFG"
tx val bank send "$ADMIN" "$GATE" $((500 * ATOM))uatom >/dev/null || fail "seed: $LAST_ERR"
tx val bank send "$ADMIN" "$KEEPER" $((10 * ATOM))uatom >/dev/null || fail "fund the keeper: $LAST_ERR"
[[ $(jq -r .free <<<"$(pos)") == $((500 * ATOM)) ]] && pass "buffer seeded: free 500 ATOM" || fail "free after seeding"

# ---------------------------------------------------------------------------
step "2. The trades, each against its quote and the balances"
# EnterDirect: hATOM minted for the gate, deposited for the user in the same transaction.
Q=$(gq "{\"quote_entry\":{\"amount\":\"$((300 * ATOM))\",\"route\":\"direct\"}}")
[[ $(jq -r .available <<<"$Q") == true ]] || fail "direct quote: $Q"
S0=$(shares_of "$RECV")
RES=$(exec_wasm user "$GATE" "{\"enter_direct\":{\"recipient\":\"$RECV\",\"min_out\":\"$(jq -r .shares <<<"$Q")\"}}" --amount $((300 * ATOM))uatom) || fail "enter_direct: $LAST_ERR"
gas "enter_direct" "$RES"
GOT=$(( $(shares_of "$RECV") - S0 ))
[[ $GOT == $(jq -r .shares <<<"$Q") && $(wattr "$RES" hatom_minted | jq -r '.[0]') == $(jq -r .hatom_minted <<<"$Q") ]] \
  && pass "EnterDirect 300 ATOM: $GOT shares (quote $(jq -r .shares <<<"$Q")), hATOM minted $(jq -r .hatom_minted <<<"$Q") as quoted" || fail "enter_direct got $GOT, quote $Q"
[[ $(balance "$GATE" "$HDENOM") == 0 ]] && pass "the gate keeps no hATOM" || fail "the gate holds hATOM"
inv "$RES" "EnterDirect"
# The user's shares for the exits.
exec_wasm user "$GATE" "{\"enter_direct\":{}}" --amount $((600 * ATOM))uatom >/dev/null || fail "enter_direct (user): $LAST_ERR"

# ExitInstant: three exits build the inventory; the first sets the price reference.
for i in 1 2 3; do
  S=$((100 * ATOM))
  Q=$(gq "{\"quote_exit\":{\"shares\":\"$S\",\"route\":\"instant\"}}")
  [[ $(jq -r .available <<<"$Q") == true ]] || fail "instant quote: $Q"
  A0=$(balance "$RECV" uatom); I0=$(jq -r .inventory_shares <<<"$(pos)")
  RES=$(exec_wasm user "$GATE" "{\"exit_instant\":{\"recipient\":\"$RECV\",\"min_out\":\"$(jq -r .atom <<<"$Q")\"}}" --amount "$S$SHARES") || fail "exit_instant: $LAST_ERR"
  [[ $i == 1 ]] && gas "exit_instant" "$RES"
  GOT=$(( $(balance "$RECV" uatom) - A0 ))
  [[ $GOT == $(jq -r .atom <<<"$Q") && $(jq -r .inventory_shares <<<"$(pos)") == $((I0 + S)) ]] \
    && pass "ExitInstant $i: 100 shares -> $GOT uatom (quote $(jq -r .atom <<<"$Q"), discount $(jq -r .discount_bps <<<"$Q") bps), inventory +$S" || fail "exit_instant got $GOT, quote $Q"
  inv "$RES" "ExitInstant $i"
done
[[ $(jq -r .price_ref <<<"$(pos)") != null ]] && pass "price reference set: $(jq -r .price_ref <<<"$(pos)") uatom per share" || fail "no price reference"

# EnterSwap: shares from the inventory, with the entry bonus.
Q=$(gq "{\"quote_entry\":{\"amount\":\"$((20 * ATOM))\",\"route\":\"swap\"}}")
[[ $(jq -r .available <<<"$Q") == true ]] || fail "swap quote: $Q"
S0=$(shares_of "$RECV"); I0=$(jq -r .inventory_shares <<<"$(pos)")
RES=$(exec_wasm user2 "$GATE" "{\"enter_swap\":{\"recipient\":\"$RECV\",\"min_out\":\"$(jq -r .shares <<<"$Q")\"}}" --amount $((20 * ATOM))uatom) || fail "enter_swap: $LAST_ERR"
gas "enter_swap" "$RES"
GOT=$(( $(shares_of "$RECV") - S0 ))
[[ $GOT == $(jq -r .shares <<<"$Q") && $(jq -r .inventory_shares <<<"$(pos)") == $((I0 - GOT)) ]] \
  && pass "EnterSwap 20 ATOM: $GOT shares (quote $(jq -r .shares <<<"$Q"), bonus $(jq -r .bonus_bps <<<"$Q") bps) from the inventory" || fail "enter_swap got $GOT, quote $Q"
inv "$RES" "EnterSwap"

# ---------------------------------------------------------------------------
step "3. Unwind: QueueNotEmpty, then Compound, vault withdrawal, burn, LSM redeems in one transaction"
exec_wasm keeper "$GATE" "{\"set_batch_target\":{\"shares\":\"$((250 * ATOM))\"}}" >/dev/null || fail "set_batch_target: $LAST_ERR"
pass "keeper's batch target: $(jq -r .batch_target <<<"$(pos)") shares"
# A queued withdrawal: the vault's hATOM out for deployment, then a user's withdrawal is queued.
exec_wasm val "$VAULT" "{\"withdraw_for_deployment\":{\"amount\":\"$((100000 * ATOM))\"}}" >/dev/null || fail "withdraw_for_deployment: $LAST_ERR"
exec_wasm user "$VAULT" '{"withdraw":{}}' --amount "$((10 * ATOM))$SHARES" >/dev/null || fail "user withdraw: $LAST_ERR"
NF=$(smart "$VAULT" '{"withdrawal_queue_info":{}}' | jq -r .info.non_funded_withdrawal_amount)
(( NF > 0 )) || fail "the withdrawal was not queued"
expect_fail "unfunded queued withdrawals" user wasm execute "$GATE" "{\"unwind\":{\"shares\":\"$((50 * ATOM))\"}}"
pass "Unwind refused while the vault has $NF hATOM of unfunded queued withdrawals (QueueNotEmpty)"
exec_wasm val "$VAULT" '{"deposit_from_deployment":{}}' --amount "$(balance "$ADMIN" "$HDENOM")$HDENOM" >/dev/null || fail "deposit_from_deployment: $LAST_ERR"
exec_wasm val "$VAULT" '{"fulfill_pending_withdrawals":{"limit":10}}' >/dev/null || fail "fulfill: $LAST_ERR"
[[ $(smart "$VAULT" '{"withdrawal_queue_info":{}}' | jq -r .info.non_funded_withdrawal_amount) == 0 ]] && pass "queue funded" || fail "queue still unfunded"

wait_blocks 3   # some rewards for hATOM's Compound
U=$((150 * ATOM))
EXPECTED=$(smart "$VAULT" "{\"shares_equivalent_value\":{\"shares\":\"$U\"}}" | jq -r .)
I0=$(jq -r .inventory_shares <<<"$(pos)")
RES=$(exec_wasm user2 "$GATE" "{\"unwind\":{\"shares\":\"$U\"}}") || fail "unwind: $LAST_ERR"
gas "unwind (150 shares)" "$RES"
UNWIND_RES=$RES
COMPOUNDS=$(jq --arg h "$HATOM" '[.events[] | select(.type=="wasm") | select(any(.attributes[]; .key=="_contract_address" and .value==$h)) | select(any(.attributes[]; .key=="action" and .value=="compound"))] | length' <<<"$RES")
[[ $COMPOUNDS -ge 1 && $(wattr "$RES" compound_skipped | jq length) == 0 ]] && pass "hATOM Compound ran first (rewards $(attr "$RES" wasm rewards | jq -r '.[0] // "?"'))" || fail "no Compound in the Unwind"
[[ $(wattr "$RES" hatom_expected | jq -r '.[0]') == "$EXPECTED" ]] && pass "vault withdrawal paid at once: $EXPECTED hATOM = SharesEquivalentValue($U)" || fail "hatom_expected $(wattr "$RES" hatom_expected) vs $EXPECTED"
REDEEMS=$(wattr "$RES" redeem)
NLEGS=$(jq length <<<"$REDEEMS")
[[ $NLEGS -ge 1 && $NLEGS == $(wattr "$RES" legs | jq -r '.[0]') ]] && pass "hATOM Burn: out $(wattr "$RES" burn_out | jq -r '.[0]') in $NLEGS LSM shares" || fail "redeems $REDEEMS"
LIQ=$(jq '[.events[] | select(.type | test("redeem"; "i"))] | length' <<<"$RES")
(( LIQ >= NLEGS )) && pass "x/liquid redeem events: $LIQ ($(jq -r '[.events[] | select(.type | test("redeem"; "i")) | .type] | unique | join(",")' <<<"$RES"))" || fail "no x/liquid redeem event: $(jq -c '[.events[].type] | unique' <<<"$RES")"
DELS=$(gate_delegations)
for r in $(jq -r '.[]' <<<"$REDEEMS"); do
  amt=${r%%[!0-9]*}; denom=${r#"$amt"}; v=${denom%%/*}
  got=$(jq -r --arg v "$v" '[.[] | select(.v==$v) | .a] | add // 0' <<<"$DELS")
  (( got >= amt - 1 && got <= amt )) && pass "MsgRedeemTokensForShares: $amt $denom -> the gate's delegation to $v is $got" || fail "delegation to $v: $got, redeemed $amt"
done
[[ $(lsm_balances "$GATE") == 0 && $(balance "$GATE" "$HDENOM") == 0 ]] && pass "the gate holds no LSM shares and no hATOM after" || fail "LSM shares or hATOM left"
[[ $(jq -r .inventory_shares <<<"$(pos)") == $((I0 - U)) && $(jq -r .unwound_in_interval <<<"$(pos)") == "$U" ]] && pass "inventory -$U, unwound_in_interval $U" || fail "inventory after unwind"
inv "$RES" "Unwind"

# ---------------------------------------------------------------------------
step "4. ProcessBatch: the undelegations, their replies (completion_time, amount), a follow-up batch, NotDue"
N=$(jq length <<<"$DELS")
(( N >= 2 )) || fail "the gate delegates to $N validator(s): a follow-up batch needs 2"
exec_wasm val "$GATE" "{\"update_config\":{\"settings\":{\"undelegate_max_validators\":$((N - 1))}}}" >/dev/null || fail "update_config: $LAST_ERR"
# check_batch <tx json> <batch id> <count>: each undelegation against the chain's unbonding entry.
check_batch() {
  local res=$1 id=$2 n=$3 sum=0 u v a c entry cns
  [[ $(wattr "$res" undelegated | jq length) == "$n" ]] || fail "batch $id: $(wattr "$res" undelegated) undelegations, wanted $n"
  for u in $(wattr "$res" undelegated | jq -r '.[]'); do
    v=${u%%:*}; a=${u##*:}
    entry=$(q staking unbonding-delegation "$GATE" "$v" | jq -c '(.unbond // .).entries | max_by(.creation_height)')
    cns=$(ns "$(jq -r .completion_time <<<"$entry")")
    c=$(gq "{\"entries\":{\"validator\":\"$v\"}}" | jq -r --argjson id "$id" '.validators[0].entries[] | select(.[1]==$id) | .[0]')
    [[ $(jq -r .initial_balance <<<"$entry") == "$a" && "$c" == "$cns" ]] \
      && pass "batch $id: undelegated $a from $v, completion $(jq -r .completion_time <<<"$entry") (reply = chain entry)" \
      || fail "batch $id, $v: reply $a / $c, chain $(jq -c . <<<"$entry")"
    sum=$((sum + a))
  done
  local b; b=$(gq '{"batches":{}}' | jq -c --argjson id "$id" '.batches[] | select(.id==$id)')
  [[ $(jq -r .amount <<<"$b") == "$sum" && $(jq -r .capacity <<<"$b") == $((sum * 9490 / 10000)) && $(wattr "$res" batch_created | jq -r '.[0]') == "$id" ]] \
    && pass "batch $id: amount $sum, capacity $(jq -r .capacity <<<"$b") (less 510 bps), completion $(jq -r .completion <<<"$b")" || fail "batch $id: $b"
}
RES=$(exec_wasm user "$GATE" '{"process_batch":{}}') || fail "process_batch: $LAST_ERR"
gas "process_batch ($((N - 1)) undelegations)" "$RES"
check_batch "$RES" 1 $((N - 1)); inv "$RES" "ProcessBatch 1"
RES=$(exec_wasm user "$GATE" '{"process_batch":{}}') || fail "follow-up process_batch: $LAST_ERR"
gas "process_batch (1 undelegation)" "$RES"
check_batch "$RES" 2 1; inv "$RES" "ProcessBatch 2"
pass "the validator left out by the fan-out went into a follow-up batch at once"
expect_fail "nothing to do" user wasm execute "$GATE" '{"process_batch":{}}'
pass "a third ProcessBatch with nothing left delegated: NothingToDo"
RES=$(exec_wasm user2 "$GATE" "{\"unwind\":{\"shares\":\"$((20 * ATOM))\"}}") || fail "small unwind: $LAST_ERR"
inv "$RES" "Unwind (20 shares)"
expect_fail "not due yet" user wasm execute "$GATE" '{"process_batch":{}}'
pass "delegated again to validators with an entry from this interval: NotDue (one entry per validator per batch_interval_s)"
[[ $(jq -r .totals.unbonded <<<"$(pos)") == $(gq '{"batches":{}}' | jq '[.batches[].amount | tonumber] | add') ]] && pass "totals.unbonded = the batches' amounts" || fail "totals.unbonded"
B1=$(gq '{"batches":{}}' | jq -c '.batches[] | select(.id==1)')
B2=$(gq '{"batches":{}}' | jq -c '.batches[] | select(.id==2)')

# ---------------------------------------------------------------------------
step "5. BookExit on batch 1, against its quote"
S=$((50 * ATOM))
Q=$(gq "{\"quote_exit\":{\"shares\":\"$S\",\"route\":{\"booked\":{\"batch_id\":1}}}}")
[[ $(jq -r .available <<<"$Q") == true ]] || fail "booked quote: $Q"
RES=$(exec_wasm user "$GATE" "{\"book_exit\":{\"batch_id\":1,\"recipient\":\"$RECV2\"}}" --amount "$S$SHARES") || fail "book_exit: $LAST_ERR"
gas "book_exit" "$RES"
OWED=$(wattr "$RES" atom_owed | jq -r '.[0]'); QA=$(jq -r .atom <<<"$Q")
# hATOM's rate moves block by block after a Compound (the true-up is released over time): the
# booking is priced one block after its quote.
python3 -c "import sys; a,b=int(sys.argv[1]),int(sys.argv[2]); sys.exit(0 if abs(a-b)*10000 <= b else 1)" "$OWED" "$QA" \
  && pass "BookExit 50 shares: $OWED uatom owed at $(jq -r .maturity <<<"$Q") (quote $QA, discount $(jq -r .discount_bps <<<"$Q") bps)" || fail "owed $OWED vs quote $QA"
BK=$(gq "{\"bookings\":{\"owner\":\"$RECV2\"}}" | jq -c '.bookings[0]')
BOOKING_ID=$(jq -r .id <<<"$BK")
[[ $(jq -r .amount <<<"$BK") == "$OWED" && $(gq '{"batches":{}}' | jq -r '.batches[] | select(.id==1) | .booked') == "$OWED" ]] && pass "booking $BOOKING_ID recorded; batch 1 booked $OWED of capacity $(jq -r .capacity <<<"$B1")" || fail "booking $BK"
inv "$RES" "BookExit"

# ---------------------------------------------------------------------------
if [[ $LONG == 1 ]]; then
  step "5b. (long) After batch_interval_s: the chain's max_entries refuses an undelegation, skipped; a fresh validator is undelegated"
  # A fourth validator, made the most over-weight in hATOM's basket so the gate's next burn takes
  # from it and from one validator the gate already unbonds from.
  G keys show v4 "${KR[@]}" >/dev/null 2>&1 || G keys add v4 "${KR[@]}" >/dev/null 2>&1
  tx val bank send "$ADMIN" "$(addr v4)" 10000000uatom >/dev/null || fail "fund v4"
  PK=$(python3 -c "import os,base64;print(base64.b64encode(os.urandom(32)).decode())")
  cat > "$H/v4.json" <<EOF
{"pubkey":{"@type":"/cosmos.crypto.ed25519.PubKey","key":"$PK"},"amount":"1000000uatom","moniker":"v4",
 "commission-rate":"0.05","commission-max-rate":"0.20","commission-max-change-rate":"0.01","min-self-delegation":"1"}
EOF
  tx v4 staking create-validator "$H/v4.json" >/dev/null || fail "create validator v4: $LAST_ERR"
  VAL4=$(G keys show v4 --bech val -a "${KR[@]}")
  wait_blocks 2
  exec_wasm val "$HATOM" "{\"set_basket\":{\"basket\":$(jq -nc --arg a "$VAL1" --arg b "$VAL2" --arg c "$VAL3" --arg d "$VAL4" '[{validator:$a,weight_bps:3400},{validator:$b,weight_bps:3300},{validator:$c,weight_bps:3200},{validator:$d,weight_bps:100}]')}}" >/dev/null || fail "set_basket: $LAST_ERR"
  exec_wasm user "$HATOM" "{\"mint_from_native\":{\"validator\":\"$VAL4\"}}" --amount $((100 * ATOM))uatom >/dev/null || fail "pinned mint v4: $LAST_ERR"
  exec_wasm user "$HATOM" "{\"mint_from_native\":{\"validator\":\"$VAL3\"}}" --amount $((200 * ATOM))uatom >/dev/null || fail "pinned mint v3: $LAST_ERR"
  keep_node_majority
  exec_wasm val "$GATE" '{"update_config":{"settings":{"burn_max_legs":2,"undelegate_max_validators":10}}}' >/dev/null || fail "update_config: $LAST_ERR"
  U2=$((60 * ATOM))
  H2=$(smart "$VAULT" "{\"shares_equivalent_value\":{\"shares\":\"$U2\"}}" | jq -r .)
  PLAN=$(smart "$HATOM" "{\"simulate_burn\":{\"amount\":\"$H2\",\"max_legs\":2}}" | jq -c '[.allocation[] | select(.amount != "0") | .validator]')
  [[ $(jq length <<<"$PLAN") == 2 && $(jq --arg d "$VAL4" 'index($d) != null' <<<"$PLAN") == true ]] || fail "the burn plan is not v4 and one more: $PLAN"
  RES=$(exec_wasm user2 "$GATE" "{\"unwind\":{\"shares\":\"$U2\"}}") || fail "unwind 2: $LAST_ERR"
  gas "unwind (60 shares, 2 legs)" "$RES"
  inv "$RES" "Unwind 2"
  OLD=$(jq -r --arg d "$VAL4" '[.[] | select(. != $d)][0]' <<<"$PLAN")
  [[ $(gq "{\"entries\":{\"validator\":\"$OLD\"}}" | jq '.validators[0].entries | length') -ge 1 ]] || fail "$OLD has no live gate entry: no refusal to show"
  pass "Unwind 2 redeemed into $VAL4 (fresh) and $OLD (a live entry from batch $(gq "{\"entries\":{\"validator\":\"$OLD\"}}" | jq -r '.validators[0].entries[0][1]'))"
  T=$(( $(jq -r .created <<<"$B2") / 1000000000 + 7920 + 5 ))
  echo "  waiting for batch_interval_s after batch 2 (until $(date -r $T), about $(( (T - $(block_time)) / 60 )) min)"
  wait_until $T
  RES=$(exec_wasm user "$GATE" '{"process_batch":{}}') || fail "process_batch 3: $LAST_ERR"
  gas "process_batch (refused skipped, 1 undelegated)" "$RES"
  SK=$(wattr "$RES" skipped_validator | jq -c .); WHY=$(wattr "$RES" skipped_reason | jq -r '.[0] // ""')
  [[ $(jq --arg o "$OLD" 'index($o) != null' <<<"$SK") == true ]] && pass "the chain refused the undelegation from $OLD (max_entries $CHAIN_MAX_ENTRIES, its entry still unbonding): skipped ($(jq length <<<"$SK") skipped in all), reason: $WHY" || fail "skipped $SK ($WHY), wanted $OLD among them"
  check_batch "$RES" 3 1
  [[ $(wattr "$RES" undelegated | jq -r '.[0]') == "$VAL4":* ]] && pass "batch 3 undelegated the fresh validator $VAL4" || fail "batch 3: $(wattr "$RES" undelegated)"
  inv "$RES" "ProcessBatch 3"
fi

# ---------------------------------------------------------------------------
step "6. Maturity: the cursor, the reserved ATOM, ClaimBookings; WithdrawProfit and Sweep around it"
C1=$(( $(jq -r .completion <<<"$B1") / 1000000000 )); C2=$(( $(jq -r .completion <<<"$B2") / 1000000000 ))
T=$(( (C1 > C2 ? C1 : C2) + MARGIN + 3 ))
echo "  waiting for batches 1 and 2 to mature (until $(date -r $T), about $(( (T - $(block_time)) / 60 + 1 )) min)"
wait_until $T
wait_blocks 2
P=$(pos)
[[ $(jq -r .reserved <<<"$P") == "$OWED" ]] && pass "matured: reserved = $OWED (batch 1's booking), atom_balance $(jq -r .atom_balance <<<"$P"), free $(jq -r .free <<<"$P")" || fail "reserved $(jq -r .reserved <<<"$P"), wanted $OWED"
[[ $(gq '{"batches":{}}' | jq '[.batches[] | select(.id==1 or .id==2)] | length') == 0 ]] && pass "batches 1 and 2 no longer in flight" || fail "batches still listed"
FREE=$(jq -r .free <<<"$P"); T0=$(balance "$TREASURY" uatom)
RES=$(exec_wasm val "$GATE" "{\"withdraw_profit\":{\"atom\":\"$FREE\"}}") || fail "withdraw_profit: $LAST_ERR"
inv "$RES" "WithdrawProfit"
P=$(pos)
[[ $(( $(balance "$TREASURY" uatom) - T0 )) == "$FREE" && $(jq -r .atom_balance <<<"$P") == "$OWED" && $(jq -r .free <<<"$P") == 0 ]] \
  && pass "WithdrawProfit: all of free ($FREE uatom) to the profit recipient; the reserved $OWED stays" || fail "after withdraw_profit: $P"
expect_fail "free buffer is too low" val wasm execute "$GATE" '{"withdraw_profit":{"atom":"1"}}'
pass "WithdrawProfit of 1 uatom more: refused (BufferTooLow), the reserved ATOM is not spendable"
expect_fail "unauthorized" val wasm execute "$GATE" '{"sweep":{"denom":"uatom"}}'
pass "Sweep of ATOM refused"
exec_wasm user "$HATOM" '{"mint_from_native":{}}' --amount 2000000uatom >/dev/null || fail "mint hATOM: $LAST_ERR"
tx user bank send "$USER" "$GATE" "1000000$HDENOM" >/dev/null || fail "stray hATOM: $LAST_ERR"
T0=$(balance "$TREASURY" "$HDENOM")
RES=$(exec_wasm val "$GATE" "{\"sweep\":{\"denom\":\"$HDENOM\"}}") || fail "sweep: $LAST_ERR"
[[ $(( $(balance "$TREASURY" "$HDENOM") - T0 )) == 1000000 && $(balance "$GATE" uatom) == "$OWED" ]] && pass "Sweep of a stray hATOM to the profit recipient; the gate's ATOM unchanged ($OWED)" || fail "sweep"
R0=$(balance "$RECV2" uatom)
RES=$(exec_wasm user "$GATE" "{\"claim_bookings\":{\"booking_ids\":[$BOOKING_ID]}}") || fail "claim_bookings: $LAST_ERR"
gas "claim_bookings (1)" "$RES"
[[ $(( $(balance "$RECV2" uatom) - R0 )) == "$OWED" && $(jq -r .reserved <<<"$(pos)") == 0 ]] && pass "ClaimBookings paid $OWED uatom to the booking's owner; reserved 0" || fail "claim: $(pos)"
inv "$RES" "ClaimBookings"
RES=$(exec_wasm user "$GATE" "{\"claim_bookings\":{\"booking_ids\":[$BOOKING_ID]}}") || fail "second claim: $LAST_ERR"
[[ $(wattr "$RES" not_found | jq length) == 1 ]] && pass "claiming it again: skipped (not_found), nothing paid" || fail "second claim"

step "Gas"
printf '%s' "$GAS_REPORT"
G query wasm contract-state smart "$GATE" '{"position":{}}' --home "$H" -o json | jq -c '.data.totals'
echo "e2e-gate: all passed"
