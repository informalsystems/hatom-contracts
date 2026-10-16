#!/usr/bin/env bash
# The `basket` field of the InstantiateMsg (or of SetBasket) from a delegator's delegations on the
# Hub: each validator's share of the delegated ATOM in basis points, summing to exactly 10,000.
#   scripts/basket-from-delegations.sh <delegator> [node]
# prints the JSON array on stdout and the warnings on stderr. Needs gaiad, jq and python3.
#   GAIAD            the binary (default gaiad)
#   MAX_COMMISSION  the commission maximum of the instantiate message (default 0.05)
#   MAX_BASKET_SIZE the basket's size cap, when the message sets one (default none: every basket
#                   validator must be bonded, so the Hub's active set bounds the basket)
# Largest remainder: every validator gets the floor of its share, the units left go to the largest
# remainders; a tie goes to the larger delegation, then to the lower validator address. A
# validator that is not bonded, is jailed or charges more than the maximum is kept and warned about.
# A validator whose share is under one basis point cannot be in a basket (weights are above 0): it
# is left out, with a warning.
set -euo pipefail
[[ $# -ge 1 && $# -le 2 ]] || { echo "usage: $0 <delegator> [node]" >&2; exit 2; }
DELEGATOR=$1
NODE=()
if [[ -n "${2:-}" ]]; then NODE=(--node "$2"); fi
GAIAD=${GAIAD:-gaiad}
MAX_COMMISSION=${MAX_COMMISSION:-0.05}
MAX_BASKET_SIZE=${MAX_BASKET_SIZE:-}

DELEGATIONS=$("$GAIAD" query staking delegations "$DELEGATOR" ${NODE[@]+"${NODE[@]}"} --page-limit 1000 -o json)
VALIDATORS=$("$GAIAD" query staking validators ${NODE[@]+"${NODE[@]}"} --page-limit 1000 -o json)

DELEGATIONS=$DELEGATIONS VALIDATORS=$VALIDATORS python3 -I - "$MAX_COMMISSION" "$MAX_BASKET_SIZE" <<'PY'
import json, os, sys
from decimal import Decimal

max_commission = Decimal(sys.argv[1])
max_size = int(sys.argv[2]) if sys.argv[2] else None
delegations = json.loads(os.environ["DELEGATIONS"]).get("delegation_responses") or []
validators = {v["operator_address"]: v for v in json.loads(os.environ["VALIDATORS"]).get("validators") or []}


def warn(msg):
    print("warning: " + msg, file=sys.stderr)


stake = {}
for d in delegations:
    addr = d["delegation"]["validator_address"]
    stake[addr] = stake.get(addr, 0) + int(d["balance"]["amount"])
stake = {a: x for a, x in stake.items() if x > 0}
total = sum(stake.values())
if total == 0:
    sys.exit("error: no delegations")

for addr in sorted(stake):
    v = validators.get(addr)
    if v is None:
        warn(f"{addr}: not in the validator list")
        continue
    if v.get("status") != "BOND_STATUS_BONDED":
        warn(f"{addr}: not bonded ({v.get('status')})")
    if v.get("jailed"):
        warn(f"{addr}: jailed")
    rate = Decimal(v["commission"]["commission_rates"]["rate"])
    if rate > max_commission:
        warn(f"{addr}: commission {rate} above the maximum {max_commission}")

# Largest remainder over total * 10000.
floors = {a: x * 10_000 // total for a, x in stake.items()}
rems = {a: x * 10_000 % total for a, x in stake.items()}
order = sorted(stake, key=lambda a: (-rems[a], -stake[a], a))
for a in order[: 10_000 - sum(floors.values())]:
    floors[a] += 1

basket = []
for a in sorted(floors, key=lambda a: (-floors[a], a)):
    if floors[a] == 0:
        warn(f"{a}: under one basis point of the stake, left out")
        continue
    basket.append({"validator": a, "weight_bps": floors[a]})
if max_size is not None and len(basket) > max_size:
    warn(f"{len(basket)} validators, above max_basket_size {max_size}")
print(json.dumps(basket))
PY
