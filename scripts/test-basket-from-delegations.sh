#!/usr/bin/env bash
# scripts/basket-from-delegations.sh against canned gaiad answers (scripts/fixtures/basket), never a
# node. Run by scripts/check.sh.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
export GAIAD="$here/fixtures/basket/gaiad"
script="$here/basket-from-delegations.sh"
err=$(mktemp); trap 'rm -f "$err"' EXIT

fail() { echo "test-basket-from-delegations: $*" >&2; exit 1; }
contains() { grep -qF -- "$1" "$err" || fail "stderr lacks: $1 (got: $(cat "$err"))"; }

out=$("$script" cosmos1dao tcp://node.example:26657 2>"$err")
want='[{"validator": "cosmosvaloper1testd", "weight_bps": 2500}, {"validator": "cosmosvaloper1testa", "weight_bps": 1667}, {"validator": "cosmosvaloper1testb", "weight_bps": 1667}, {"validator": "cosmosvaloper1testc", "weight_bps": 1667}, {"validator": "cosmosvaloper1testf", "weight_bps": 1666}, {"validator": "cosmosvaloper1teste", "weight_bps": 833}]'
[[ $out == "$want" ]] || fail "basket: $out"
[[ $(jq '[.[].weight_bps] | add' <<<"$out") == 10000 ]] || fail "the weights do not sum to 10000"
contains "cosmosvaloper1testd: not bonded (BOND_STATUS_UNBONDING)"
contains "cosmosvaloper1testd: jailed"
contains "cosmosvaloper1teste: not bonded (BOND_STATUS_UNBONDED)"
contains "cosmosvaloper1testf: commission 0.100000000000000000 above the maximum 0.05"
! grep -q "testa\|testb\|testc" "$err" || fail "a healthy validator was warned about"

MAX_BASKET_SIZE=3 "$script" cosmos1dao >/dev/null 2>"$err"
contains "6 validators, above max_basket_size 3"

MAX_COMMISSION=0.1 "$script" cosmos1dao >/dev/null 2>"$err"
! grep -q "commission" "$err" || fail "a commission at the maximum was warned about"

# The same input twice gives the same output.
[[ $("$script" cosmos1dao 2>/dev/null) == "$out" ]] || fail "not deterministic"

# A share under one basis point is left out, the rest still sums to 10000.
DELEGATIONS_FIXTURE=delegations-dust.json "$script" cosmos1dao >"$err.out" 2>"$err"
contains "cosmosvaloper1testg: under one basis point of the stake, left out"
[[ $(jq '[.[].weight_bps] | add' "$err.out") == 10000 ]] || fail "dust: weights do not sum to 10000"
rm -f "$err.out"

if DELEGATIONS_FIXTURE=delegations-empty.json "$script" cosmos1dao >/dev/null 2>"$err"; then fail "no delegations accepted"; fi
contains "no delegations"
echo "test-basket-from-delegations: passed"
