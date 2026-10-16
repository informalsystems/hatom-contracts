//! Pure math for the LST: the imbalance score and fee, the allocations, the share math. No
//! storage, no queries.
//!
//! Amounts are bond-denom base units. Everything that multiplies two amounts goes through
//! `Uint256` so 18-decimal chains can't overflow.

use cosmwasm_std::{Decimal256, StdError, StdResult, Uint128, Uint256};

pub const BPS: u32 = 10_000;

/// One basket entry as seen by the allocation math.
#[cosmwasm_schema::cw_serde]
#[derive(Eq)]
pub struct Slot {
    /// Target weight in bps; 0 for validators being removed.
    pub weight_bps: u32,
    /// Tokens currently delegated.
    pub amount: Uint128,
}

fn total(slots: &[Slot]) -> Uint128 {
    slots.iter().map(|s| s.amount).sum()
}

/// Imbalance score `Φ = λ · Σ (x_i − w_i·T)² / T`, in base units (floored).
pub fn imbalance(slots: &[Slot], lambda: Decimal256) -> Uint256 {
    let t = Uint256::from(total(slots));
    if t.is_zero() {
        return Uint256::zero();
    }

    let bps = Uint256::from(BPS);
    // (x_i·BPS − w_i·T)² summed, then scaled back by BPS² and divided by T.
    let mut sum = Uint256::zero();
    for s in slots {
        let a = Uint256::from(s.amount) * bps;
        let b = Uint256::from(s.weight_bps) * t;
        let d = if a > b { a - b } else { b - a };
        sum += d * d;
    }
    (sum / (bps * bps) / t).mul_floor(lambda)
}

/// Signed change in imbalance, as (penalty, rebate): exactly one is non-zero.
pub fn imbalance_delta(before: &[Slot], after: &[Slot], lambda: Decimal256) -> (Uint128, Uint128) {
    let b = imbalance(before, lambda);
    let a = imbalance(after, lambda);

    let clamp = |v: Uint256| Uint128::try_from(v).unwrap_or(Uint128::MAX);
    if a >= b {
        (clamp(a - b), Uint128::zero())
    } else {
        (Uint128::zero(), clamp(b - a))
    }
}

/// Parameters bounding the imbalance fee.
#[cosmwasm_schema::cw_serde]
pub struct ImbalanceLimits {
    pub lambda: Decimal256,
    /// Operations whose exact penalty exceeds this share of their amount are rejected.
    pub max_fee_bps: u32,
    pub max_rebate_bps: u32,
    /// Rebates are switched off (e.g. during the cooldown after a basket change).
    pub rebates_paused: bool,
    /// Removal legs below this (base units) are folded into a larger one (`allocate_removal`):
    /// `min_removal_leg(bond_denom_decimals)`. Not stored (a pending mint only adds).
    #[serde(skip, default = "legacy_min_leg")]
    pub min_leg: Uint128,
}

/// The serde default of `ImbalanceLimits::min_leg`, which is not stored: the smallest removal leg at
/// 6 decimals. A pending mint never removes, so it is not read there.
fn legacy_min_leg() -> Uint128 {
    Uint128::new(1_000)
}

/// The smallest removal leg: a thousandth of a whole token (1,000 base units at 6 decimals, 10¹⁵
/// at 18), at least 1.
pub fn min_removal_leg(bond_denom_decimals: u32) -> Uint128 {
    let mut x = 1u128;
    for _ in 3..bond_denom_decimals.min(33) {
        x *= 10;
    }
    Uint128::new(x)
}

/// Outcome of pricing a move from `before` to `after`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImbalanceFee {
    /// (penalty, rebate): the penalty is exact, the rebate never exceeds the exact improvement.
    Ok(Uint128, Uint128),
    /// The exact penalty is above `max_fee_bps` of the amount: the operation must be rejected.
    TooHigh { fee: Uint128, fee_bps: u32 },
}

/// Price a move exactly: penalties are never capped, so the imbalance part of
/// any sequence of operations telescopes to `Φ(end) − Φ(start)`; rebates are only ever reduced
/// (by caps, the budget or a pause), which can't create value for the caller.
pub fn imbalance_fee(
    before: &[Slot],
    after: &[Slot],
    amount: Uint128,
    budget: Uint128,
    limits: &ImbalanceLimits,
) -> ImbalanceFee {
    let (penalty, rebate) = imbalance_delta(before, after, limits.lambda);

    if penalty > amount.multiply_ratio(limits.max_fee_bps, BPS) {
        let fee_bps = if amount.is_zero() {
            u32::MAX
        } else {
            penalty
                .multiply_ratio(BPS, amount)
                .u128()
                .min(u32::MAX as u128) as u32
        };
        return ImbalanceFee::TooHigh {
            fee: penalty,
            fee_bps,
        };
    }

    let rebate = if limits.rebates_paused {
        Uint128::zero()
    } else {
        rebate
            .min(amount.multiply_ratio(limits.max_rebate_bps, BPS))
            .min(budget)
    };
    ImbalanceFee::Ok(penalty, rebate)
}

/// Excess of each slot over its target once the total becomes `t_after`, times BPS (signed).
fn excess_scaled(slots: &[Slot], t_after: Uint128) -> StdResult<Vec<i128>> {
    let t = i128::try_from(t_after.u128()).map_err(|_| StdError::generic_err("total too large"))?;

    slots
        .iter()
        .map(|s| {
            let x = i128::try_from(s.amount.u128())
                .map_err(|_| StdError::generic_err("amount too large"))?;
            x.checked_mul(BPS as i128)
                .and_then(|a| a.checked_sub((s.weight_bps as i128).checked_mul(t)?))
                .ok_or_else(|| StdError::generic_err("overflow in excess"))
        })
        .collect()
}

/// Water-fill: find per-slot amounts `r_i` with `Σ r_i = amount` that bring the basket as close
/// to target as possible. `removing` takes from the most over-weight first (burns); otherwise
/// adds to the most under-weight first (compounding). `eligible[i] == false` excludes a slot.
fn water_fill(
    slots: &[Slot],
    eligible: &[bool],
    amount: Uint128,
    removing: bool,
) -> StdResult<Vec<Uint128>> {
    let n = slots.len();
    let mut out = vec![Uint128::zero(); n];
    if amount.is_zero() {
        return Ok(out);
    }

    let t = total(slots);
    let t_after = if removing {
        t.checked_sub(amount)
            .map_err(|_| StdError::generic_err("not enough delegated to remove"))?
    } else {
        t + amount
    };

    let e = excess_scaled(slots, t_after)?;

    let cap: Vec<i128> = slots
        .iter()
        .zip(eligible)
        .map(|(s, &ok)| {
            if !ok {
                0
            } else if removing {
                s.amount.u128() as i128
            } else {
                i128::MAX / 4
            }
        })
        .collect();

    let need = amount.u128() as i128;

    // f(level) = Σ clamp(g_i(level), 0, cap_i) in base units, monotone in level.
    // removing: g_i = (e_i − level)/BPS, decreasing in level.
    // adding:   g_i = (level − e_i)/BPS, increasing in level.
    let bps = BPS as i128;
    let f = |level: i128| -> i128 {
        let mut sum: i128 = 0;
        for i in 0..n {
            if cap[i] == 0 {
                continue;
            }
            let g = if removing { e[i] - level } else { level - e[i] };
            let g = (g / bps).clamp(0, cap[i]);
            sum = sum.saturating_add(g);
        }
        sum
    };

    let span = need.saturating_mul(bps).saturating_add(bps);
    let (min_e, max_e) = (
        e.iter().copied().min().unwrap_or(0),
        e.iter().copied().max().unwrap_or(0),
    );

    let (mut lo, mut hi) = (min_e.saturating_sub(span), max_e.saturating_add(span));

    if removing {
        // Largest level with f(level) >= need.
        if f(lo) < need {
            return Err(StdError::generic_err("not enough eligible delegation"));
        }
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if f(mid) >= need {
                lo = mid
            } else {
                hi = mid
            }
        }
    } else {
        // Smallest level with f(level) >= need.
        if f(hi) < need {
            return Err(StdError::generic_err("no eligible validator to add to"));
        }
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if f(mid) >= need {
                hi = mid
            } else {
                lo = mid
            }
        }
        lo = hi;
    }

    let mut got: i128 = 0;
    for i in 0..n {
        if cap[i] == 0 {
            continue;
        }
        let g = if removing { e[i] - lo } else { lo - e[i] };
        let g = (g / bps).clamp(0, cap[i]);
        out[i] = Uint128::new(g as u128);
        got += g;
    }

    // Trim the overshoot (< one unit per slot) from the largest allocations.
    let mut extra = got - need;
    while extra > 0 {
        let i = (0..n)
            .filter(|&i| !out[i].is_zero())
            .max_by_key(|&i| out[i])
            .ok_or_else(|| StdError::generic_err("allocation underflow"))?;
        out[i] -= Uint128::one();
        extra -= 1;
    }

    Ok(out)
}

/// Split a removal of `amount` over eligible slots, most over-weight first; legs under `min_leg`
/// (`min_removal_leg`) folded into a larger one.
pub fn allocate_removal(
    slots: &[Slot],
    eligible: &[bool],
    amount: Uint128,
    min_leg: Uint128,
) -> StdResult<Vec<Uint128>> {
    let mut out = water_fill(slots, eligible, amount, true)?;
    fold_dust(&mut out, slots, min_leg);
    Ok(out)
}

/// Each removal leg becomes an LSM share that is redeemed: a dust leg can redeem to zero tokens
/// and fail the whole transaction. Fold dust legs into the largest leg that has room.
fn fold_dust(out: &mut [Uint128], slots: &[Slot], min_leg: Uint128) {
    for i in 0..out.len() {
        if out[i].is_zero() || out[i] >= min_leg {
            continue;
        }
        let dust = out[i];
        let target = (0..out.len())
            .filter(|&j| j != i && out[j] >= min_leg && slots[j].amount >= out[j] + dust)
            .max_by_key(|&j| out[j]);
        if let Some(j) = target {
            out[j] += dust;
            out[i] = Uint128::zero();
        }
    }
}

/// The removal `net` in the caller's proportions (`legs`: slot index and bps of the payout, each
/// slot once, summing to `BPS`): `⌊net · bps / BPS⌋` per leg, the remainder (fewer units than
/// legs) to the largest leg with room (the first on ties), dust legs folded as `allocate_removal`
/// folds them. `Σ out == net`, or an error when the legs' stake can't carry it (`split_capacity`).
/// (Plain loops here and below: iterator adapters cost the wasm a few hundred bytes each.)
pub fn allocate_split(
    slots: &[Slot],
    legs: &[(usize, u32)],
    net: Uint128,
    min_leg: Uint128,
) -> StdResult<Vec<Uint128>> {
    let short = || StdError::generic_err("not enough delegated for the split");
    let mut out = vec![Uint128::zero(); slots.len()];
    let mut rest = net;

    for &(i, bps) in legs {
        let part = net.multiply_ratio(bps, BPS);
        out[i] += part;
        if out[i] > slots[i].amount {
            return Err(short());
        }
        rest = rest.checked_sub(part)?;
    }

    while !rest.is_zero() {
        let mut best: Option<usize> = None;
        for &(i, _) in legs {
            if slots[i].amount > out[i]
                && best.is_none_or(|b| out[i] > out[b] || (out[i] == out[b] && i < b))
            {
                best = Some(i);
            }
        }

        let i = best.ok_or_else(short)?;
        let unit = rest.min(slots[i].amount - out[i]);
        out[i] += unit;
        rest -= unit;
    }

    fold_dust(&mut out, slots, min_leg);
    Ok(out)
}

/// The largest payout a split can carry, `min ⌊amount · BPS / bps⌋` over its legs, and the leg
/// that binds (the first on ties). `None` for no leg.
pub fn split_capacity(slots: &[Slot], legs: &[(usize, u32)]) -> Option<(Uint128, (usize, u32))> {
    let mut least: Option<(Uint128, (usize, u32))> = None;

    for &(i, bps) in legs {
        if bps == 0 {
            continue;
        }
        let cap = Uint256::from(slots[i].amount) * Uint256::from(BPS) / Uint256::from(bps);
        let cap = Uint128::try_from(cap).unwrap_or(Uint128::MAX);

        if least.is_none_or(|(c, _)| cap < c) {
            least = Some((cap, (i, bps)));
        }
    }
    least
}

/// The removal leg floor at 6 decimals (`min_removal_leg(6)`).
pub const MIN_REMOVAL_LEG: u128 = 1_000;

/// Split an addition of `amount` over eligible slots with a non-zero weight, most under-weight
/// first. Callers pass `eligible = false` for validators that can't receive stake (e.g. jailed).
pub fn allocate_addition(
    slots: &[Slot],
    eligible: &[bool],
    amount: Uint128,
) -> StdResult<Vec<Uint128>> {
    let eligible: Vec<bool> = slots
        .iter()
        .zip(eligible)
        .map(|(s, &ok)| ok && s.weight_bps > 0)
        .collect();
    water_fill(slots, &eligible, amount, false)
}

/// The `k` most under-weight slots among `eligible` ones with a weight (ties: lower index), as
/// a mask: the default mint's and Compound's delegation targets (the K cap).
pub fn most_underweight_k(slots: &[Slot], eligible: &[bool], k: usize) -> Vec<bool> {
    let t = total(slots);
    let e = excess_scaled(slots, t).unwrap_or_else(|_| vec![0; slots.len()]);

    let mut idx: Vec<usize> = (0..slots.len())
        .filter(|&i| eligible[i] && slots[i].weight_bps > 0)
        .collect();

    idx.sort_by_key(|&i| (e[i], i));

    let mut mask = vec![false; slots.len()];
    for &i in idx.iter().take(k) {
        mask[i] = true;
    }
    mask
}

/// The `k` most over-weight `eligible` slots with a delegation (ties: lower index), extended one
/// by one while they can't cover `need` (coverage extension): the automatic burn's sources.
pub fn most_overweight_k(slots: &[Slot], eligible: &[bool], k: usize, need: Uint128) -> Vec<bool> {
    let t = total(slots);
    let e = excess_scaled(slots, t).unwrap_or_else(|_| vec![0; slots.len()]);

    let mut idx: Vec<usize> = (0..slots.len())
        .filter(|&i| eligible[i] && !slots[i].amount.is_zero())
        .collect();

    idx.sort_by_key(|&i| (std::cmp::Reverse(e[i]), i));

    let mut mask = vec![false; slots.len()];
    let mut covered = Uint128::zero();

    for (n, &i) in idx.iter().enumerate() {
        if n >= k && covered >= need {
            break;
        }
        mask[i] = true;
        covered += slots[i].amount;
    }
    mask
}

/// Target weights once the validator at `index` is removed: its weight becomes 0
/// and the others are scaled up pro rata to sum to `BPS` again, floored, with the rounding
/// remainder going to the largest weight (the first one on ties). Validators already at 0 stay
/// at 0. `None` when no other validator has a weight, since nothing could take it.
pub fn remove_weight(weights: &[u32], index: usize) -> Option<Vec<u32>> {
    let rest: u64 = weights
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != index)
        .map(|(_, &w)| w as u64)
        .sum();
    if rest == 0 || index >= weights.len() {
        return None;
    }

    let mut out: Vec<u32> = weights
        .iter()
        .enumerate()
        .map(|(i, &w)| {
            if i == index {
                0
            } else {
                (w as u64 * BPS as u64 / rest) as u32
            }
        })
        .collect();

    let largest = (0..out.len())
        .filter(|&i| i != index)
        .max_by_key(|&i| (weights[i], std::cmp::Reverse(i)))?;
    out[largest] += BPS - out.iter().sum::<u32>();
    Some(out)
}

/// Apply signed per-slot changes to a copy of the slots.
pub fn with_changes(slots: &[Slot], add: &[Uint128], remove: &[Uint128]) -> StdResult<Vec<Slot>> {
    slots
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let a = add.get(i).copied().unwrap_or_default();
            let r = remove.get(i).copied().unwrap_or_default();
            Ok(Slot {
                weight_bps: s.weight_bps,
                amount: s.amount.checked_add(a)?.checked_sub(r)?,
            })
        })
        .collect()
}

/// LST minted for a deposit worth `value` (floored, in the existing holders' favour).
/// `supply == 0` mints 1:1.
pub fn shares_for_value(
    value: Uint128,
    holders_value: Uint256,
    supply: Uint128,
) -> StdResult<Uint128> {
    if supply.is_zero() || holders_value.is_zero() {
        return Ok(value);
    }
    let shares = Uint256::from(value) * Uint256::from(supply) / holders_value;
    Ok(Uint128::try_from(shares)?)
}

/// Bond-denom value of `shares` LST (floored, in the existing holders' favour).
pub fn value_for_shares(
    shares: Uint128,
    holders_value: Uint256,
    supply: Uint128,
) -> StdResult<Uint128> {
    if supply.is_zero() {
        return Err(StdError::generic_err("no supply"));
    }
    let v = Uint256::from(shares) * holders_value / Uint256::from(supply);
    Ok(Uint128::try_from(v)?)
}

/// `rate_after >= rate_before`, with `tolerance` base units of slack on the value side.
/// Rates are compared as fractions `value / supply` to avoid decimals.
pub fn rate_not_decreased(
    value_before: Uint256,
    supply_before: Uint128,
    value_after: Uint256,
    supply_after: Uint128,
    tolerance: Uint128,
) -> bool {
    if supply_before.is_zero() || supply_after.is_zero() {
        return true;
    }
    (value_after + Uint256::from(tolerance)) * Uint256::from(supply_before)
        >= value_before * Uint256::from(supply_after)
}

/// LST to mint so fee recipients own exactly `fee_value` once everything is compounded:
/// `shares = supply · fee_value / (value_after − fee_value)`.
pub fn fee_shares(supply: Uint128, value_after: Uint256, fee_value: Uint128) -> StdResult<Uint128> {
    let fee = Uint256::from(fee_value);
    if fee.is_zero() || supply.is_zero() || value_after <= fee {
        return Ok(Uint128::zero());
    }
    Ok(Uint128::try_from(
        Uint256::from(supply) * fee / (value_after - fee),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(v: &[(u32, u128)]) -> Vec<Slot> {
        v.iter()
            .map(|&(w, a)| Slot {
                weight_bps: w,
                amount: Uint128::new(a),
            })
            .collect()
    }
    const ATOM: u128 = 1_000_000;

    #[test]
    fn imbalance_is_zero_on_target() {
        let s = slots(&[(5000, 50 * ATOM), (5000, 50 * ATOM)]);
        assert_eq!(imbalance(&s, Decimal256::percent(10)), Uint256::zero());
    }

    #[test]
    fn imbalance_matches_design_examples() {
        // 3 equal validators, 100k total, λ = 0.1.
        let lambda = Decimal256::percent(10);
        let third = 100_000 * ATOM / 3;
        let before = slots(&[(3334, third), (3333, third), (3333, third)]);
        let small = slots(&[(3334, third + 1_000 * ATOM), (3333, third), (3333, third)]);
        let big = slots(&[(3334, third + 10_000 * ATOM), (3333, third), (3333, third)]);
        let (p1, r1) = imbalance_delta(&before, &small, lambda);
        let (p2, _) = imbalance_delta(&before, &big, lambda);
        assert!(r1.is_zero());
        // ≈ 0.07% of 1k and ≈ 0.6% of 10k.
        assert!(
            p1 > Uint128::new(500_000) && p1 < Uint128::new(800_000),
            "{p1}"
        );
        assert!(
            p2 > Uint128::new(55 * ATOM) && p2 < Uint128::new(65 * ATOM),
            "{p2}"
        );
    }

    #[test]
    fn round_trip_nets_zero_imbalance_fee() {
        let lambda = Decimal256::percent(10);
        let a = slots(&[(5000, 60 * ATOM), (5000, 40 * ATOM)]);
        let b = slots(&[(5000, 70 * ATOM), (5000, 40 * ATOM)]);
        let (p, _) = imbalance_delta(&a, &b, lambda);
        let (_, r) = imbalance_delta(&b, &a, lambda);
        assert_eq!(p, r);
    }

    #[test]
    fn splitting_a_move_costs_the_same() {
        let lambda = Decimal256::percent(10);
        let a = slots(&[(5000, 50 * ATOM), (5000, 50 * ATOM)]);
        let mid = slots(&[(5000, 55 * ATOM), (5000, 50 * ATOM)]);
        let b = slots(&[(5000, 60 * ATOM), (5000, 50 * ATOM)]);
        let (whole, _) = imbalance_delta(&a, &b, lambda);
        let (p1, _) = imbalance_delta(&a, &mid, lambda);
        let (p2, _) = imbalance_delta(&mid, &b, lambda);
        assert!(whole.u128().abs_diff((p1 + p2).u128()) <= 1);
    }

    #[test]
    fn oversized_penalty_is_rejected_and_rebate_limited() {
        let mut limits = ImbalanceLimits {
            lambda: Decimal256::one(),
            max_fee_bps: 200,
            max_rebate_bps: 100,
            rebates_paused: false,
            min_leg: Uint128::new(MIN_REMOVAL_LEG),
        };
        let a = slots(&[(5000, 50 * ATOM), (5000, 50 * ATOM)]);
        let b = slots(&[(5000, 90 * ATOM), (5000, 50 * ATOM)]);
        assert!(matches!(
            imbalance_fee(&a, &b, Uint128::new(40 * ATOM), Uint128::zero(), &limits),
            ImbalanceFee::TooHigh { .. }
        ));
        assert_eq!(
            imbalance_fee(&b, &a, Uint128::new(40 * ATOM), Uint128::new(123), &limits),
            ImbalanceFee::Ok(Uint128::zero(), Uint128::new(123))
        );
        limits.rebates_paused = true;
        assert_eq!(
            imbalance_fee(&b, &a, Uint128::new(40 * ATOM), Uint128::new(123), &limits),
            ImbalanceFee::Ok(Uint128::zero(), Uint128::zero())
        );
    }

    /// The property behind "can't be gamed": for any closed loop of operations, exact
    /// penalties minus (possibly reduced) rebates is >= 0.
    #[test]
    fn closed_loops_never_pay_out() {
        let limits = ImbalanceLimits {
            lambda: Decimal256::percent(10),
            max_fee_bps: 10_000,
            max_rebate_bps: 10_000,
            rebates_paused: false,
            min_leg: Uint128::new(MIN_REMOVAL_LEG),
        };
        let start = slots(&[(4000, 400 * ATOM), (3000, 300 * ATOM), (3000, 300 * ATOM)]);
        // Deterministic pseudo-random walks that come back to `start`.
        let mut seed: u64 = 42;
        let mut rnd = |m: u128| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed as u128) % m
        };
        for _ in 0..200 {
            let mut path = vec![start.clone()];
            for _ in 0..6 {
                let cur = path.last().unwrap().clone();
                let i = rnd(3) as usize;
                let delta = Uint128::new(rnd(200 * ATOM) + 1);
                let mut next = cur.clone();
                if rnd(2) == 0 || next[i].amount <= delta {
                    next[i].amount += delta;
                } else {
                    next[i].amount -= delta;
                }
                path.push(next);
            }
            path.push(start.clone());
            let (mut paid, mut received) = (0u128, 0u128);
            for w in path.windows(2) {
                let amount = w[0][0].amount.abs_diff(w[1][0].amount)
                    + w[0][1].amount.abs_diff(w[1][1].amount)
                    + w[0][2].amount.abs_diff(w[1][2].amount);
                match imbalance_fee(&w[0], &w[1], amount, Uint128::MAX, &limits) {
                    ImbalanceFee::Ok(p, r) => {
                        paid += p.u128();
                        received += r.u128();
                    }
                    ImbalanceFee::TooHigh { .. } => unreachable!(),
                }
            }
            // Φ is a pure function of the state (floors included), so a closed loop nets out
            // exactly: with uncapped rebates, penalties paid == rebates received, to the unit.
            assert_eq!(received, paid, "closed loop must net to zero");
        }
    }

    #[test]
    fn removal_takes_from_most_overweight_first() {
        let s = slots(&[(5000, 70 * ATOM), (5000, 30 * ATOM)]);
        let r = allocate_removal(
            &s,
            &[true, true],
            Uint128::new(20 * ATOM),
            Uint128::new(MIN_REMOVAL_LEG),
        )
        .unwrap();
        assert_eq!(r, vec![Uint128::new(20 * ATOM), Uint128::zero()]);
        let r = allocate_removal(
            &s,
            &[true, true],
            Uint128::new(60 * ATOM),
            Uint128::new(MIN_REMOVAL_LEG),
        )
        .unwrap();
        assert_eq!(r[0] + r[1], Uint128::new(60 * ATOM));
        // Ends balanced: 20/20.
        assert_eq!(r[0], Uint128::new(50 * ATOM));
    }

    #[test]
    fn removal_respects_eligibility_and_availability() {
        let s = slots(&[(5000, 70 * ATOM), (5000, 30 * ATOM)]);
        let r = allocate_removal(
            &s,
            &[false, true],
            Uint128::new(20 * ATOM),
            Uint128::new(MIN_REMOVAL_LEG),
        )
        .unwrap();
        assert_eq!(r, vec![Uint128::zero(), Uint128::new(20 * ATOM)]);
        assert!(allocate_removal(
            &s,
            &[false, true],
            Uint128::new(31 * ATOM),
            Uint128::new(MIN_REMOVAL_LEG)
        )
        .is_err());
        assert!(allocate_removal(
            &s,
            &[true, true],
            Uint128::new(101 * ATOM),
            Uint128::new(MIN_REMOVAL_LEG)
        )
        .is_err());
    }

    #[test]
    fn removal_drains_zero_weight_validators_first() {
        let s = slots(&[(0, 10 * ATOM), (5000, 50 * ATOM), (5000, 50 * ATOM)]);
        let r = allocate_removal(
            &s,
            &[true, true, true],
            Uint128::new(10 * ATOM),
            Uint128::new(MIN_REMOVAL_LEG),
        )
        .unwrap();
        assert_eq!(r[0], Uint128::new(10 * ATOM));
    }

    #[test]
    fn addition_fills_most_underweight_and_skips_zero_weight() {
        let s = slots(&[(0, 10 * ATOM), (5000, 30 * ATOM), (5000, 50 * ATOM)]);
        let all = [true, true, true];
        let a = allocate_addition(&s, &all, Uint128::new(10 * ATOM)).unwrap();
        assert_eq!(
            a,
            vec![Uint128::zero(), Uint128::new(10 * ATOM), Uint128::zero()]
        );
        let a = allocate_addition(&s, &all, Uint128::new(30 * ATOM)).unwrap();
        assert_eq!(a[0], Uint128::zero());
        assert_eq!(a[1] + a[2], Uint128::new(30 * ATOM));
        // A jailed validator is skipped even if it's the most under-weight.
        let a = allocate_addition(&s, &[true, false, true], Uint128::new(10 * ATOM)).unwrap();
        assert_eq!(
            a,
            vec![Uint128::zero(), Uint128::zero(), Uint128::new(10 * ATOM)]
        );
    }

    #[test]
    fn allocation_works_with_18_decimals() {
        let e18: u128 = 1_000_000_000_000_000_000;
        let s = slots(&[(5000, 700_000_000 * e18), (5000, 300_000_000 * e18)]);
        let r = allocate_removal(
            &s,
            &[true, true],
            Uint128::new(123_456_789 * e18 + 7),
            Uint128::new(MIN_REMOVAL_LEG),
        )
        .unwrap();
        assert_eq!(r[0] + r[1], Uint128::new(123_456_789 * e18 + 7));
        let lambda = Decimal256::percent(10);
        let after = with_changes(&s, &[], &r).unwrap();
        let _ = imbalance_delta(&s, &after, lambda);
    }

    #[test]
    fn share_math_rounds_in_the_existing_holders_favour() {
        let v = Uint256::from(1_000_003u128);
        let s = Uint128::new(1_000_000);
        let minted = shares_for_value(Uint128::new(100), v, s).unwrap();
        let back = value_for_shares(minted, v + Uint256::from(100u128), s + minted).unwrap();
        assert!(back <= Uint128::new(100));
    }

    #[test]
    fn fee_shares_give_exact_ownership() {
        // 1000 supply, value after 1100 of which 10 is fees -> fee holders own 10.
        let sh = fee_shares(
            Uint128::new(1000),
            Uint256::from(1100u128),
            Uint128::new(10),
        )
        .unwrap();
        let owned = value_for_shares(sh, Uint256::from(1100u128), Uint128::new(1000) + sh).unwrap();
        assert!(owned <= Uint128::new(10) && owned >= Uint128::new(9));
    }

    #[test]
    fn remove_weight_renormalizes_pro_rata() {
        assert_eq!(
            remove_weight(&[5000, 3000, 2000], 2),
            Some(vec![6250, 3750, 0])
        );
        assert_eq!(remove_weight(&[7000, 3000], 0), Some(vec![0, 10_000]));
        // Rounding remainder to the largest, first on ties; zero weights stay zero.
        assert_eq!(
            remove_weight(&[3334, 3333, 3333], 0),
            Some(vec![0, 5000, 5000])
        );
        assert_eq!(
            remove_weight(&[1, 3333, 3333, 3333], 0),
            Some(vec![0, 3334, 3333, 3333])
        );
        assert_eq!(remove_weight(&[0, 9999, 1], 2), Some(vec![0, 10_000, 0]));
        // The last validator with a weight can't be removed.
        assert_eq!(remove_weight(&[10_000], 0), None);
        assert_eq!(remove_weight(&[0, 10_000], 1), None);
        assert_eq!(remove_weight(&[5000, 5000], 2), None);
        // Always sums to BPS, never lowers a remaining weight.
        let mut seed = 7u64;
        for _ in 0..500 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let n = 2 + (seed % 9) as usize;
            let mut w: Vec<u32> = (0..n)
                .map(|i| 1 + ((seed >> (i * 5)) % 3000) as u32)
                .collect();
            let sum: u32 = w.iter().sum();
            w.iter_mut().for_each(|x| *x = *x * BPS / sum);
            w[0] += BPS - w.iter().sum::<u32>();
            let j = (seed % n as u64) as usize;
            let out = remove_weight(&w, j).unwrap();
            assert_eq!(out.iter().sum::<u32>(), BPS);
            assert_eq!(out[j], 0);
            assert!(out
                .iter()
                .zip(&w)
                .enumerate()
                .all(|(i, (o, x))| i == j || o >= x));
        }
    }

    /// Weight-0 validators in Φ: no division by a weight anywhere, T = 0 handled, and a basket
    /// whose stake sits entirely on a removed validator prices normally.
    #[test]
    fn weight_zero_slots_in_phi() {
        let lambda = Decimal256::percent(10);
        // Everything on the removed validator: Φ = λ·(x² + Σ(w_i·T)²)/T = λ·T·(1 + Σw_i²).
        let s = slots(&[(0, 100 * ATOM), (5000, 0), (5000, 0)]);
        assert_eq!(imbalance(&s, lambda), Uint256::from(15 * ATOM));
        assert_eq!(
            imbalance(&slots(&[(0, 0), (10_000, 0)]), lambda),
            Uint256::zero()
        );
        // Draining it is always an improvement, adding to it never is.
        let drained = slots(&[(0, 90 * ATOM), (5000, 0), (5000, 0)]);
        let (p, r) = imbalance_delta(&s, &drained, lambda);
        assert!(p.is_zero() && r > Uint128::zero());
        let mut adding = s.clone();
        adding[0].amount += Uint128::new(ATOM);
        let (p, _) = imbalance_delta(&s, &adding, lambda);
        assert!(p > Uint128::zero());
        let balanced = slots(&[(0, 10 * ATOM), (5000, 45 * ATOM), (5000, 45 * ATOM)]);
        let (p, _) = imbalance_delta(
            &balanced,
            &with_changes(&balanced, &[Uint128::new(ATOM)], &[]).unwrap(),
            lambda,
        );
        assert!(p > Uint128::zero());
        // Additions skip it; removals drain it first; a full drain leaves Φ = 0 on target.
        assert_eq!(
            allocate_addition(&balanced, &[true, true, true], Uint128::new(10 * ATOM)).unwrap()[0],
            Uint128::zero()
        );
        assert_eq!(
            allocate_removal(
                &balanced,
                &[true, true, true],
                Uint128::new(10 * ATOM),
                Uint128::new(MIN_REMOVAL_LEG)
            )
            .unwrap()[0],
            Uint128::new(10 * ATOM)
        );
        assert_eq!(
            imbalance(
                &slots(&[(0, 0), (5000, 45 * ATOM), (5000, 45 * ATOM)]),
                lambda
            ),
            Uint256::zero()
        );
    }

    /// No dust removal legs (they could redeem to zero and fail the deposit of the shares).
    /// The removal floor is a thousandth of a whole token at any decimals (the
    /// SDK's `minRemovalLeg` equals it: ts/sdk/test/model.test.ts).
    #[test]
    fn the_removal_floor_scales_with_decimals() {
        assert_eq!(min_removal_leg(6), Uint128::new(MIN_REMOVAL_LEG));
        assert_eq!(min_removal_leg(18), Uint128::new(10u128.pow(15)));
        assert_eq!(
            (min_removal_leg(0), min_removal_leg(3)),
            (Uint128::one(), Uint128::one())
        );
        let e = 10u128.pow(15);
        let s = [
            Slot {
                weight_bps: 5_000,
                amount: Uint128::new(10u128.pow(21)),
            },
            Slot {
                weight_bps: 5_000,
                amount: Uint128::new(10u128.pow(21) - 2 * e),
            },
        ];
        let amount = Uint128::new(3 * e);
        assert_eq!(
            allocate_removal(&s, &[true, true], amount, min_removal_leg(18)).unwrap(),
            vec![amount, Uint128::zero()]
        );
        assert_eq!(
            allocate_removal(&s, &[true, true], amount, min_removal_leg(6)).unwrap(),
            vec![Uint128::new(25 * e / 10), Uint128::new(5 * e / 10)]
        );
    }

    #[test]
    fn removal_has_no_dust_legs() {
        let s = |v: &[(u32, u128)]| {
            v.iter()
                .map(|&(w, a)| Slot {
                    weight_bps: w,
                    amount: Uint128::new(a),
                })
                .collect::<Vec<_>>()
        };
        let slots = s(&[
            (4000, 1_000_000_000),
            (3000, 749_999_990),
            (3000, 750_000_300),
        ]);
        let mut folded = 0;
        for amount in (1..400).map(|k| k * 2_501) {
            let raw = water_fill(&slots, &[true, true, true], Uint128::new(amount), true).unwrap();
            if raw
                .iter()
                .any(|x| !x.is_zero() && x.u128() < MIN_REMOVAL_LEG)
            {
                folded += 1;
            }
            let out = allocate_removal(
                &slots,
                &[true, true, true],
                Uint128::new(amount),
                Uint128::new(MIN_REMOVAL_LEG),
            )
            .unwrap();
            assert_eq!(out.iter().map(|x| x.u128()).sum::<u128>(), amount);
            let big = out.iter().any(|x| x.u128() >= MIN_REMOVAL_LEG);
            for (j, x) in out.iter().enumerate() {
                assert!(
                    x.is_zero() || x.u128() >= MIN_REMOVAL_LEG || !big,
                    "dust leg {x} at {j} for {amount}: {out:?}"
                );
                assert!(*x <= slots[j].amount);
            }
        }
        assert!(folded > 0, "the basket should produce dust legs to fold");
    }

    /// A caller's split: each leg its floored share, the remainder on the largest leg with room,
    /// the sum exact, a leg never above its stake, dust folded; past the split's capacity an error.
    #[test]
    fn a_split_is_allocated_in_its_proportions() {
        let s = slots(&[(4000, 400 * ATOM), (3000, 300 * ATOM), (3000, 4 * ATOM)]);
        let leg = Uint128::new(MIN_REMOVAL_LEG);
        let split = |legs: &[(usize, u32)], net: u128| {
            allocate_split(&s, legs, Uint128::new(net), leg)
                .map(|o| o.iter().map(|x| x.u128()).collect::<Vec<_>>())
        };
        assert_eq!(
            split(&[(0, 5_500), (1, 4_500)], 100 * ATOM).unwrap(),
            vec![55 * ATOM, 45 * ATOM, 0]
        );
        assert_eq!(split(&[(1, 10_000)], 7).unwrap(), vec![0, 7, 0]);
        // 3 333 / 3 333 / 3 334 of 10 000 001: floors 3 333 000, 3 333 000, 3 334 000 and one unit
        // left, to the largest leg.
        assert_eq!(
            split(&[(0, 3_333), (1, 3_333), (2, 3_334)], 10_000_001).unwrap(),
            vec![3_333_000, 3_333_000, 3_334_001]
        );
        // The largest leg is full: the remainder goes to the next (the first of two alike).
        let full = slots(&[(4000, 400 * ATOM), (3000, 400 * ATOM), (3000, 3_334_000)]);
        assert_eq!(
            allocate_split(
                &full,
                &[(0, 3_333), (1, 3_333), (2, 3_334)],
                Uint128::new(10_000_001),
                leg
            )
            .unwrap()[0],
            Uint128::new(3_333_001)
        );
        // A 1 bps leg of 5 ATOM is 500 units, under the floor: folded into the largest leg.
        assert_eq!(
            split(&[(0, 9_999), (1, 1)], 5 * ATOM).unwrap(),
            vec![5 * ATOM, 0, 0]
        );
        assert_eq!(
            split(&[(0, 9_999), (1, 1)], 10 * ATOM).unwrap(),
            vec![9_999_000, 1_000, 0]
        );
        // Only dust: nothing to fold into, the legs stay.
        assert_eq!(
            split(&[(0, 5_000), (1, 5_000)], 900).unwrap(),
            vec![450, 450, 0]
        );
        // The capacity: the leg that binds, the first on ties; at it the split fits, a unit past it it doesn't.
        assert_eq!(
            split_capacity(&s, &[(0, 5_000), (2, 5_000)]),
            Some((Uint128::new(8 * ATOM), (2, 5_000)))
        );
        assert_eq!(
            split_capacity(&s, &[(1, 7_500), (0, 2_500)]),
            Some((Uint128::new(400 * ATOM), (1, 7_500)))
        );
        assert_eq!(
            split_capacity(&slots(&[(5000, 8), (5000, 8)]), &[(1, 5_000), (0, 5_000)]),
            Some((Uint128::new(16), (1, 5_000)))
        );
        assert_eq!(split_capacity(&s, &[]), None);
        assert_eq!(
            split(&[(0, 5_000), (2, 5_000)], 8 * ATOM).unwrap(),
            vec![4 * ATOM, 0, 4 * ATOM]
        );
        assert!(split(&[(0, 5_000), (2, 5_000)], 8 * ATOM + 2).is_err());
        // 18 decimals, a share of 1 bps of a stake near the top of the range: no overflow.
        let e18: u128 = 1_000_000_000_000_000_000;
        let big = slots(&[(5000, 700_000_000_000 * e18), (5000, 300_000_000_000 * e18)]);
        let out = allocate_split(
            &big,
            &[(0, 1), (1, 9_999)],
            Uint128::new(123_456_789 * e18 + 7),
            min_removal_leg(18),
        )
        .unwrap();
        assert_eq!(out[0] + out[1], Uint128::new(123_456_789 * e18 + 7));
        assert_eq!(
            split_capacity(&big, &[(0, 1), (1, 9_999)]).unwrap().1,
            (1, 9_999)
        );
        assert_eq!(
            split_capacity(&slots(&[(10_000, u128::MAX)]), &[(0, 1)]),
            Some((Uint128::MAX, (0, 1)))
        );
    }

    /// A basket total past i128 is an error, never a silent wrap.
    #[test]
    fn excess_refuses_a_total_past_i128() {
        // `u128::MAX as i128` is -1: a plain cast would wrap without an error.
        assert!(excess_scaled(&slots(&[(10_000, 1)]), Uint128::MAX).is_err());
    }
}
