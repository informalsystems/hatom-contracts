//! Pricing of mints and burns, shared by the execution and the simulations (a simulation is exact
//! by construction).

use crate::math::{
    allocate_removal, allocate_split, imbalance_fee, shares_for_value, split_capacity,
    value_for_shares, with_changes, ImbalanceFee, ImbalanceLimits, Slot, BPS,
};
use crate::msg::Params;
use cosmwasm_std::{Uint128, Uint256};

use crate::error::ContractError;

/// The imbalance limits.
pub fn limits(params: &Params, rebates_paused: bool) -> ImbalanceLimits {
    ImbalanceLimits {
        lambda: params.imbalance.lambda,
        max_fee_bps: params.imbalance.max_fee_bps,
        max_rebate_bps: params.imbalance.max_rebate_bps,
        rebates_paused,
        min_leg: crate::math::min_removal_leg(crate::chain::BOND_DENOM_DECIMALS),
    }
}

/// Exact imbalance (penalty, rebate), or a rejection when the penalty is over the limit.
pub fn fee(
    before: &[Slot],
    after: &[Slot],
    amount: Uint128,
    budget: Uint128,
    limits: &ImbalanceLimits,
) -> Result<(Uint128, Uint128), ContractError> {
    match imbalance_fee(before, after, amount, budget, limits) {
        ImbalanceFee::Ok(p, r) => Ok((p, r)),
        ImbalanceFee::TooHigh { fee_bps, .. } => Err(ContractError::ImbalanceTooHigh {
            fee_bps,
            max_bps: limits.max_fee_bps,
        }),
    }
}

#[derive(Debug)]
pub struct MintPlan {
    pub penalty: Uint128,
    pub rebate: Uint128,
    pub value_net: Uint128,
    /// LST to the recipient.
    pub user: Uint128,
}

/// Price a deposit of `amount` bond-denom value added as `add` per slot.
#[allow(clippy::too_many_arguments)]
pub fn plan_mint(
    slots: &[Slot],
    add: &[Uint128],
    amount: Uint128,
    holders_value: Uint256,
    supply: Uint128,
    budget: Uint128,
    limits: &ImbalanceLimits,
) -> Result<MintPlan, ContractError> {
    let after = with_changes(slots, add, &[])?;
    let (penalty, rebate) = fee(slots, &after, amount, budget, limits)?;

    let value_net = amount.checked_sub(penalty)? + rebate;
    let user = shares_for_value(value_net, holders_value, supply)?;

    if user.is_zero() {
        return Err(ContractError::AmountTooSmall {});
    }
    Ok(MintPlan {
        penalty,
        rebate,
        value_net,
        user,
    })
}

#[derive(Debug)]
pub struct BurnPlan {
    pub value: Uint128,
    pub penalty: Uint128,
    /// Rebate actually paid to the caller (≤ the exact improvement).
    pub rebate: Uint128,
    /// Bond-denom value paid out as LSM shares; equals `Σ removal`.
    pub net: Uint128,
    pub removal: Vec<Uint128>,
}

/// Which delegations a burn's payout is taken from, as a function of the payout.
pub enum Removal<'a> {
    /// The contract's own plan: the water-fill over the eligible slots, most over-weight first
    /// (`allocate_removal`).
    Spread(&'a [bool]),
    /// The caller's split: (slot index, bps of the payout), each slot once, summing to `BPS`
    /// (`quote::parse_split`); `validators` names the leg that lacks the stake.
    Split {
        legs: &'a [(usize, u32)],
        validators: &'a [String],
    },
}

impl Removal<'_> {
    /// The largest payout the rule can carry and, for a split, the leg that binds.
    fn capacity(&self, slots: &[Slot]) -> (Uint128, Option<(usize, u32)>) {
        match self {
            Removal::Spread(eligible) => (
                slots
                    .iter()
                    .zip(*eligible)
                    .filter(|(_, &ok)| ok)
                    .map(|(s, _)| s.amount)
                    .sum(),
                None,
            ),
            Removal::Split { legs, .. } => match split_capacity(slots, legs) {
                Some((cap, leg)) => (cap, Some(leg)),
                None => (Uint128::zero(), None),
            },
        }
    }

    /// The payout `net` as delegations to remove: over the eligible validators (`allocate_removal`) or
    /// as the caller's split (`allocate_split`); a leg under `min_leg` is folded into a larger one.
    fn allocate(
        &self,
        slots: &[Slot],
        net: Uint128,
        min_leg: Uint128,
    ) -> cosmwasm_std::StdResult<Vec<Uint128>> {
        match self {
            Removal::Spread(eligible) => allocate_removal(slots, eligible, net, min_leg),
            Removal::Split { legs, .. } => allocate_split(slots, legs, net, min_leg),
        }
    }

    /// The refusal of a payout of `needed` the rule's delegations can't carry.
    fn insufficient(
        &self,
        slots: &[Slot],
        needed: Uint128,
        available: Uint128,
        binding: Option<(usize, u32)>,
    ) -> ContractError {
        match (self, binding) {
            (Removal::Split { validators, .. }, Some((i, bps))) => ContractError::InsufficientLeg {
                validator: validators.get(i).cloned().unwrap_or_default(),
                needed: needed.multiply_ratio(bps, BPS),
                available: slots[i].amount,
            },
            _ => ContractError::InsufficientDelegation { needed, available },
        }
    }
}

/// Price a burn of `lsd_amount`. The payout depends on the fee, which depends on which
/// delegations are removed, which depends on the payout: the fair payout is the largest `net`
/// with `net ≤ net0 − penalty(net) + rebate(net)`. Iterate from above (never over-paid), then
/// bisect between the last rejected and the first admissible `net` so the caller gets exactly
/// that amount, and the penalty charged is always the exact one.
///
/// When the delegations of the `removal` rule can't cover the fair payout, the burn is rejected:
/// burning the caller's tokens for a partial payout would hand the difference to the other holders.
#[allow(clippy::too_many_arguments)]
pub fn plan_burn(
    slots: &[Slot],
    removal: &Removal,
    lsd_amount: Uint128,
    holders_value: Uint256,
    supply: Uint128,
    budget: Uint128,
    limits: &ImbalanceLimits,
) -> Result<BurnPlan, ContractError> {
    let value = value_for_shares(lsd_amount, holders_value, supply)?;
    let net0 = value;
    let (available, binding) = removal.capacity(slots);

    let max_rebate = if limits.rebates_paused {
        Uint128::zero()
    } else {
        net0.multiply_ratio(limits.max_rebate_bps, BPS).min(budget)
    };

    // (payout the pricing allows for paying `net`, penalty, removal)
    let eval = |net: Uint128| -> Result<(Uint128, Uint128, Vec<Uint128>), ContractError> {
        let out = removal.allocate(slots, net, limits.min_leg)?;
        let after = with_changes(slots, &[], &out)?;
        let (penalty, rebate) = fee(slots, &after, net0, budget, limits)?;
        Ok((net0.checked_sub(penalty)? + rebate, penalty, out))
    };

    let cap = net0 + max_rebate;
    if cap > available {
        if available.is_zero() {
            return Err(removal.insufficient(slots, net0, available, binding));
        }
        let (next, _, _) = eval(available)?;
        if next > available {
            return Err(removal.insufficient(slots, next, available, binding));
        }
    }

    let mut net = cap.min(available);
    let mut rejected: Option<Uint128> = None;
    let mut found = None;
    for _ in 0..32 {
        if net.is_zero() {
            return Err(ContractError::AmountTooSmall {});
        }
        let (next, penalty, removal) = eval(net)?;
        if next >= net {
            found = Some((net, penalty, removal));
            break;
        }
        rejected = Some(net);
        net = next;
    }

    let (mut lo, mut penalty, mut removal) = found.ok_or(ContractError::FeeDidNotConverge {})?;
    if let Some(mut hi) = rejected {
        // lo is admissible, hi isn't: find the largest admissible payout between them.
        while hi - lo > Uint128::one() {
            let mid = lo + (hi - lo) / Uint128::new(2);
            let (next, p, r) = eval(mid)?;
            if next >= mid {
                (lo, penalty, removal) = (mid, p, r);
            } else {
                hi = mid;
            }
        }
    }

    Ok(BurnPlan {
        value,
        penalty,
        // Pay `lo`; anything between `lo` and the allowed payout (rounding) stays with holders.
        rebate: (lo + penalty).saturating_sub(net0),
        net: lo,
        removal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::{imbalance_delta, Slot};
    use cosmwasm_std::Decimal256;

    const ATOM: u128 = 1_000_000;

    fn slots(v: &[(u32, u128)]) -> Vec<Slot> {
        v.iter()
            .map(|&(w, a)| Slot {
                weight_bps: w,
                amount: Uint128::new(a),
            })
            .collect()
    }

    fn lim(paused: bool) -> ImbalanceLimits {
        ImbalanceLimits {
            lambda: Decimal256::percent(10),
            max_fee_bps: 500,
            max_rebate_bps: 100,
            rebates_paused: paused,
            min_leg: Uint128::new(crate::math::MIN_REMOVAL_LEG),
        }
    }

    /// Payout == Σ removal; penalty exact; rebate ≤ exact improvement; holders never worse.
    fn check(s: &[Slot], eligible: &[bool], lsd: u128, budget: u128, paused: bool) {
        let total: u128 = s.iter().map(|x| x.amount.u128()).sum();
        let (hv, supply) = (Uint256::from(total), Uint128::new(total));

        let p = plan_burn(
            s,
            &Removal::Spread(eligible),
            Uint128::new(lsd),
            hv,
            supply,
            Uint128::new(budget),
            &lim(paused),
        )
        .unwrap();

        assert_eq!(p.net, p.removal.iter().copied().sum::<Uint128>());
        let after = with_changes(s, &[], &p.removal).unwrap();
        let (exact_p, exact_r) = imbalance_delta(s, &after, Decimal256::percent(10));
        assert_eq!(p.penalty, exact_p, "penalty must be exact");
        assert!(
            p.rebate <= exact_r,
            "rebate {} above improvement {}",
            p.rebate,
            exact_r
        );
        assert!(p.rebate <= Uint128::new(budget));
        if paused {
            assert!(p.rebate.is_zero());
        }
        // Holders keep at least value − payout − (penalty − rebate) = value − net0.
        assert!(p.net + p.penalty <= p.value + p.rebate);
    }

    #[test]
    fn burn_plan_properties() {
        let unbalanced = slots(&[(5000, 700 * ATOM), (5000, 300 * ATOM)]);
        let all = [true, true];
        for lsd in [ATOM, 10 * ATOM, 100 * ATOM, 350 * ATOM] {
            for budget in [0, 5 * ATOM, 1_000 * ATOM] {
                check(&unbalanced, &all, lsd, budget, false);
                check(&unbalanced, &all, lsd, budget, true);
                check(&unbalanced, &[true, false], lsd, budget, false);
            }
        }
        // Burning from the under-weight validator costs a penalty.
        let s = slots(&[(5000, 600 * ATOM), (5000, 400 * ATOM)]);
        check(&s, &[false, true], 20 * ATOM, 0, false);
    }

    #[test]
    fn oversized_burn_on_one_validator_is_rejected() {
        let s = slots(&[(5000, 500 * ATOM), (5000, 500 * ATOM)]);
        // 400 of 1000 out of one validator: exact fee ≈ 3.3%, over a 2% limit.
        let strict = ImbalanceLimits {
            max_fee_bps: 200,
            ..lim(false)
        };
        let r = plan_burn(
            &s,
            &Removal::Spread(&[false, true]),
            Uint128::new(400 * ATOM),
            Uint256::from(1000 * ATOM),
            Uint128::new(1000 * ATOM),
            Uint128::zero(),
            &strict,
        );
        assert!(matches!(r, Err(ContractError::ImbalanceTooHigh { .. })));
    }

    #[test]
    fn mint_plan_prices_at_the_rate() {
        let s = slots(&[(5000, 50 * ATOM), (5000, 50 * ATOM)]);
        // 100 staked for 80 units: 2 ATOM are worth 1.6 units (floored), no imbalance either way.
        let p = plan_mint(
            &s,
            &[Uint128::new(ATOM), Uint128::new(ATOM)],
            Uint128::new(2 * ATOM),
            Uint256::from(100 * ATOM),
            Uint128::new(80 * ATOM),
            Uint128::zero(),
            &lim(false),
        )
        .unwrap();
        assert_eq!(
            (p.penalty, p.rebate, p.user),
            (
                Uint128::zero(),
                Uint128::zero(),
                Uint128::new(16 * ATOM / 10)
            )
        );
        // Worth less than one unit: refused.
        let r = plan_mint(
            &s,
            &[Uint128::one(), Uint128::zero()],
            Uint128::one(),
            Uint256::from(100 * ATOM),
            Uint128::new(80 * ATOM),
            Uint128::zero(),
            &lim(false),
        );
        assert!(matches!(r, Err(ContractError::AmountTooSmall {})), "{r:?}");
    }

    /// All tokens burned for a partial payout: rejected.
    #[test]
    fn burn_beyond_eligible_delegation_is_rejected() {
        let s = slots(&[(5000, 100 * ATOM), (5000, 900 * ATOM)]);
        let r = plan_burn(
            &s,
            &Removal::Spread(&[true, false]),
            Uint128::new(500 * ATOM),
            Uint256::from(1000 * ATOM),
            Uint128::new(1000 * ATOM),
            Uint128::zero(),
            &lim(false),
        );
        assert!(
            matches!(r, Err(ContractError::InsufficientDelegation { .. })),
            "{r:?}"
        );
        // Value above everything delegated (e.g. large pending rewards): rejected too.
        let r = plan_burn(
            &s,
            &Removal::Spread(&[true, true]),
            Uint128::new(1000 * ATOM),
            Uint256::from(1200 * ATOM),
            Uint128::new(1000 * ATOM),
            Uint128::zero(),
            &lim(false),
        );
        assert!(
            matches!(r, Err(ContractError::InsufficientDelegation { .. })),
            "{r:?}"
        );
        // Within what the eligible validator holds, it works (here the over-weight one).
        let ok = plan_burn(
            &s,
            &Removal::Spread(&[false, true]),
            Uint128::new(500 * ATOM),
            Uint256::from(1000 * ATOM),
            Uint128::new(1000 * ATOM),
            Uint128::zero(),
            &lim(false),
        )
        .unwrap();
        assert_eq!(ok.removal[0], Uint128::zero());
    }

    /// The fact the exit fallback stands on: taken from every validator that holds
    /// stake, a removal never raises the imbalance beyond rounding (the proportional removal
    /// scales it down, and the water-fill does at least as well), whatever the basket, its
    /// weights, the steepness and the amount. So a burn planned that way is never refused for its
    /// penalty, and pays none to speak of. Baskets of 2 to 180 validators, 6 and 18 decimals,
    /// balanced and not, weights of 0 included.
    #[test]
    fn a_removal_over_every_validator_costs_rounding_only() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut worst = 0u128;
        for round in 0..1_500 {
            let unit = if round % 2 == 0 {
                ATOM
            } else {
                1_000_000_000_000_000_000u128
            };
            let decimals = if round % 2 == 0 { 6 } else { 18 };
            let n = [2usize, 3, 5, 16, 50, 180][round % 6];
            let mut w: Vec<u32> = (0..n)
                .map(|_| if rnd(10) == 0 { 0 } else { 1 + rnd(100) as u32 })
                .collect();
            w[0] = w[0].max(1);
            let sum: u32 = w.iter().sum();
            w.iter_mut().for_each(|x| *x = *x * 10_000 / sum);
            w[0] += 10_000 - w.iter().sum::<u32>();
            let pool = (1 + rnd(1_000_000) as u128) * unit;
            // Balanced to the unit, or anything.
            let s: Vec<Slot> = match rnd(3) {
                0 => w
                    .iter()
                    .map(|&wb| Slot {
                        weight_bps: wb,
                        amount: Uint128::new(pool * wb as u128 / 10_000),
                    })
                    .collect(),
                _ => w
                    .iter()
                    .map(|&wb| Slot {
                        weight_bps: wb,
                        amount: Uint128::new(
                            rnd(1_000_000) as u128 * unit / 1_000 * (rnd(3) as u128),
                        ),
                    })
                    .collect(),
            };
            let total: u128 = s.iter().map(|x| x.amount.u128()).sum();
            if total == 0 {
                continue;
            }
            let held: Vec<bool> = s.iter().map(|x| !x.amount.is_zero()).collect();
            let lsd = Uint128::new((total / [2u128, 10, 1_000, 1_000_000][round % 4]).max(1));
            let l = ImbalanceLimits {
                lambda: Decimal256::percent([10u64, 40, 1_000][round % 3]),
                // The burn's widest stage: refused only above the whole amount.
                max_fee_bps: BPS,
                max_rebate_bps: 0,
                rebates_paused: true,
                min_leg: crate::math::min_removal_leg(decimals),
            };
            let p = match plan_burn(
                &s,
                &Removal::Spread(&held),
                lsd,
                Uint256::from(total),
                Uint128::new(total),
                Uint128::zero(),
                &l,
            ) {
                Ok(p) => p,
                // An amount of a few base units: nothing to pay out after the fee.
                Err(ContractError::AmountTooSmall {}) => continue,
                Err(e) => panic!("round {round}: n {n}, burn {lsd} of {total}: {e}"),
            };
            let after = with_changes(&s, &[], &p.removal).unwrap();
            assert_eq!(
                p.penalty,
                imbalance_delta(&s, &after, l.lambda).0,
                "the exact difference"
            );
            // Rounding: a few base units per leg, scaled by the steepness (10 at the most); a
            // dust leg folded into another (`min_leg`) on top.
            let legs = p.removal.iter().filter(|r| !r.is_zero()).count() as u128;
            let bound = 40 * (legs + 1) + 40 * l.min_leg.u128();
            assert!(
                p.penalty.u128() <= bound,
                "round {round}: n {n}, burn {lsd} of {total}: penalty {}",
                p.penalty
            );
            worst = worst.max(p.penalty.u128() * 10_000 / p.value.u128().max(1));
        }
        assert!(
            worst <= 1,
            "the largest penalty seen: {worst} bps of the burn"
        );
    }

    /// The payout the pricing allows for paying `net` (same formula as `plan_burn`).
    fn allowed(
        s: &[Slot],
        rule: &Removal,
        net: Uint128,
        net0: Uint128,
        budget: Uint128,
        l: &ImbalanceLimits,
    ) -> Option<Uint128> {
        let removal = rule.allocate(s, net, l.min_leg).ok()?;
        let after = with_changes(s, &[], &removal).ok()?;
        let (p, r) = fee(s, &after, net0, budget, l).ok()?;
        Some(net0.checked_sub(p).ok()? + r)
    }

    /// The payout is the largest admissible one, not just the first found from above.
    /// Random baskets, 6 and 18 decimals, penalised and rebated burns.
    #[test]
    fn burn_pays_the_largest_admissible_amount() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for unit in [ATOM, 1_000_000_000_000_000_000u128] {
            for lambda in [10u64, 30, 100] {
                let l = ImbalanceLimits {
                    lambda: Decimal256::percent(lambda),
                    max_fee_bps: 1_000,
                    ..lim(false)
                };
                for _ in 0..150 {
                    let n = 2 + rnd(4) as usize;
                    let mut w: Vec<u32> = (0..n).map(|_| 1 + rnd(100) as u32).collect();
                    let sum: u32 = w.iter().sum();
                    w.iter_mut().for_each(|x| *x = *x * 10_000 / sum);
                    w[0] += 10_000 - w.iter().sum::<u32>();
                    let s: Vec<Slot> = w
                        .iter()
                        .map(|&wb| Slot {
                            weight_bps: wb,
                            amount: Uint128::new((10 + rnd(1_000) as u128) * unit),
                        })
                        .collect();
                    let total: u128 = s.iter().map(|x| x.amount.u128()).sum();
                    let eligible: Vec<bool> = (0..n).map(|i| i == 0 || rnd(3) > 0).collect();
                    let lsd = Uint128::new(total / (2 + rnd(20) as u128));
                    let budget = Uint128::new(total * rnd(3) as u128 / 1_000);
                    let hv = Uint256::from(total);
                    let supply = Uint128::new(total);
                    let eligible = Removal::Spread(&eligible);
                    let Ok(p) = plan_burn(&s, &eligible, lsd, hv, supply, budget, &l) else {
                        continue;
                    };
                    let net0 = p.value;
                    assert_eq!(p.net, p.removal.iter().copied().sum::<Uint128>());
                    assert!(p.net + p.penalty <= net0 + p.rebate, "holders worse off");
                    assert!(p.rebate <= budget);
                    // Admissible, and one more unit isn't (unless capped by the max rebate).
                    assert!(allowed(&s, &eligible, p.net, net0, budget, &l).unwrap() >= p.net);
                    let cap = net0 + net0.multiply_ratio(l.max_rebate_bps, BPS).min(budget);
                    if p.net < cap {
                        if let Some(a) =
                            allowed(&s, &eligible, p.net + Uint128::one(), net0, budget, &l)
                        {
                            assert!(
                                a < p.net + Uint128::one(),
                                "under-paid: {} admissible",
                                p.net + Uint128::one()
                            );
                        }
                    }
                }
            }
        }
    }

    /// A deterministic generator: from `seed`, each call gives a value below `n`.
    fn rng(seed: u64) -> impl FnMut(u64) -> u64 {
        let mut seed = seed;
        move |n| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        }
    }

    /// `n` weights of 1 at least summing to `BPS` (`n ≤ BPS`).
    fn weights(rnd: &mut impl FnMut(u64) -> u64, n: usize) -> Vec<u32> {
        let raw: Vec<u32> = (0..n).map(|_| 1 + rnd(100) as u32).collect();
        let sum: u32 = raw.iter().sum();
        let mut w: Vec<u32> = raw
            .iter()
            .map(|x| (x * (BPS - n as u32) / sum) + 1)
            .collect();
        w[0] += BPS - w.iter().sum::<u32>();
        w
    }

    /// A random split: 1 to 50 distinct validators, mostly ones with stake, random shares.
    fn random_split(rnd: &mut impl FnMut(u64) -> u64, s: &[Slot]) -> Vec<(usize, u32)> {
        let mut pool: Vec<usize> = (0..s.len())
            .filter(|&i| !s[i].amount.is_zero() || rnd(20) == 0)
            .collect();
        if pool.is_empty() {
            pool.push(0);
        }
        let k = (1 + rnd(50) as usize)
            .min(pool.len())
            .min(if rnd(3) == 0 { 2 } else { 50 });
        let mut legs = vec![];
        for _ in 0..k {
            legs.push(pool.swap_remove(rnd(pool.len() as u64) as usize));
        }
        legs.into_iter().zip(weights(rnd, k)).collect()
    }

    /// The proof obligation of a caller's split: on random
    /// baskets (2 to 180 validators, 6 and 18 decimals, balanced and not, weights of 0 included)
    /// and random splits (1 to 50 legs, shares summing to 10 000), under the limits a split is
    /// priced with (`plan_split`: refused only above the whole payout):
    /// - the penalty is the exact imbalance difference of the removal made;
    /// - the rebate is at most the exact improvement, the cap and the budget, and 0 under a pause;
    /// - the payout is the sum of the removal, no leg above its stake, none outside the split;
    /// - each leg is its floored share plus rounding (the remainder, a folded dust leg), and no
    ///   dust leg stays while a larger one has room for it;
    /// - holders are never worse off: `net + penalty ≤ net0 + rebate`;
    /// - the payout is the largest admissible one.
    #[test]
    fn split_plan_properties() {
        let mut rnd = rng(0x51A7_5EED_0BAD_CAFE);
        let (mut priced, mut refused, mut rebated, mut penalised, mut folded) =
            (0u32, 0u32, 0u32, 0u32, 0u32);
        for round in 0..3_000usize {
            let (unit, decimals) = if round % 2 == 0 {
                (ATOM, 6)
            } else {
                (1_000_000_000_000_000_000u128, 18)
            };
            let n = [2usize, 3, 5, 16, 50, 180][round % 6];
            let mut w: Vec<u32> = (0..n)
                .map(|_| if rnd(10) == 0 { 0 } else { 1 + rnd(100) as u32 })
                .collect();
            w[0] = w[0].max(1);
            let sum: u32 = w.iter().sum();
            w.iter_mut().for_each(|x| *x = *x * BPS / sum);
            w[0] += BPS - w.iter().sum::<u32>();
            let pool = (1 + rnd(1_000_000) as u128) * unit;
            let s: Vec<Slot> = match rnd(3) {
                0 => w
                    .iter()
                    .map(|&wb| Slot {
                        weight_bps: wb,
                        amount: Uint128::new(pool * wb as u128 / 10_000),
                    })
                    .collect(),
                _ => w
                    .iter()
                    .map(|&wb| Slot {
                        weight_bps: wb,
                        amount: Uint128::new(
                            rnd(1_000_000) as u128 * unit / 1_000 * (rnd(3) as u128),
                        ),
                    })
                    .collect(),
            };
            let total: u128 = s.iter().map(|x| x.amount.u128()).sum();
            if total == 0 {
                continue;
            }
            let legs = random_split(&mut rnd, &s);
            let names: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
            let rule = Removal::Split {
                legs: &legs,
                validators: &names,
            };
            // From dust to most of what the split's legs hold.
            let held: u128 = legs.iter().map(|&(i, _)| s[i].amount.u128()).sum();
            let lsd = Uint128::new(
                (held.max(1) / [2u128, 10, 1_000, 1_000_000, 100_000_000][round % 5])
                    .max(1 + rnd(5_000) as u128),
            );
            let paused = rnd(4) == 0;
            let budget = Uint128::new(total * rnd(3) as u128 / 1_000);
            let l = ImbalanceLimits {
                lambda: Decimal256::percent([10u64, 40, 1_000][round % 3]),
                max_fee_bps: BPS,
                // Up to the ceiling `Params::validate` allows.
                max_rebate_bps: [100u32, 0, 500][(round / 3) % 3],
                rebates_paused: paused,
                min_leg: crate::math::min_removal_leg(decimals),
            };
            let (hv, supply) = (Uint256::from(total), Uint128::new(total));
            let p = match plan_burn(&s, &rule, lsd, hv, supply, budget, &l) {
                Ok(p) => p,
                Err(ContractError::InsufficientLeg {
                    validator,
                    needed,
                    available,
                }) => {
                    let i = names.iter().position(|v| *v == validator).unwrap();
                    assert!(
                        legs.iter().any(|l| l.0 == i)
                            && available == s[i].amount
                            && needed > available,
                        "round {round}"
                    );
                    refused += 1;
                    continue;
                }
                Err(ContractError::AmountTooSmall {})
                | Err(ContractError::ImbalanceTooHigh { .. }) => {
                    refused += 1;
                    continue;
                }
                Err(e) => panic!(
                    "round {round}: n {n}, {} legs, burn {lsd} of {total}: {e}",
                    legs.len()
                ),
            };
            priced += 1;
            let net0 = p.value;
            let after = with_changes(&s, &[], &p.removal).unwrap();
            let (exact_p, exact_r) = imbalance_delta(&s, &after, l.lambda);
            assert_eq!(p.penalty, exact_p, "round {round}: the penalty is exact");
            assert!(
                p.rebate <= exact_r
                    && p.rebate <= budget
                    && p.rebate <= net0.multiply_ratio(l.max_rebate_bps, BPS),
                "round {round}: rebate {}",
                p.rebate
            );
            assert!(
                !paused || p.rebate.is_zero(),
                "round {round}: a rebate under a pause"
            );
            assert_eq!(
                p.net,
                p.removal.iter().copied().sum::<Uint128>(),
                "round {round}"
            );
            assert!(
                p.net + p.penalty <= net0 + p.rebate,
                "round {round}: holders worse off"
            );
            let share = |i: usize| {
                legs.iter()
                    .find(|l| l.0 == i)
                    .map(|l| p.net.multiply_ratio(l.1, BPS))
            };
            let big_with_room = |dust: Uint128, i: usize| {
                (0..n).any(|j| {
                    j != i && p.removal[j] >= l.min_leg && s[j].amount >= p.removal[j] + dust
                })
            };
            for (i, r) in p.removal.iter().enumerate() {
                assert!(*r <= s[i].amount, "round {round}: leg {i} above its stake");
                let Some(share) = share(i) else {
                    assert!(
                        r.is_zero(),
                        "round {round}: {r} taken from {i}, outside the split"
                    );
                    continue;
                };
                if r.is_zero() {
                    assert!(
                        share < l.min_leg,
                        "round {round}: leg {i} of {share} dropped"
                    );
                    folded += (!share.is_zero()) as u32;
                } else {
                    // Its floored share, plus the remainder (under a unit per leg) and the dust folded into it.
                    assert!(*r >= share, "round {round}: leg {i} got {r} of {share}");
                    assert!(
                        r.u128() <= share.u128() + legs.len() as u128 * l.min_leg.u128(),
                        "round {round}: leg {i} got {r} of {share}"
                    );
                    assert!(
                        *r >= l.min_leg || !big_with_room(*r, i),
                        "round {round}: dust leg {r} at {i} kept"
                    );
                }
            }
            // Admissible, and one more unit isn't (unless the rebate cap or the split's stake binds).
            assert!(
                allowed(&s, &rule, p.net, net0, budget, &l).unwrap() >= p.net,
                "round {round}"
            );
            let cap = net0
                + if paused {
                    Uint128::zero()
                } else {
                    net0.multiply_ratio(l.max_rebate_bps, BPS).min(budget)
                };
            if p.net < cap {
                if let Some(a) = allowed(&s, &rule, p.net + Uint128::one(), net0, budget, &l) {
                    assert!(
                        a < p.net + Uint128::one(),
                        "round {round}: under-paid, {} admissible",
                        p.net + Uint128::one()
                    );
                }
            }
            rebated += (!p.rebate.is_zero()) as u32;
            penalised += (!p.penalty.is_zero()) as u32;
        }
        // The walk covers what it claims to.
        assert!(priced > 1_500 && refused > 50 && rebated > 100 && penalised > 500 && folded > 20, "{priced} priced, {refused} refused, {rebated} rebated, {penalised} penalised, {folded} folded");
    }

    /// A pinned exit is a split of one leg: a burn through one validator
    /// is a split of one leg at 10 000. For random states and every validator, the two rules give
    /// the same plan field by field, or the same refusal, under the same limits (the pinned exit's
    /// own, and a split's).
    #[test]
    fn a_one_leg_split_is_the_pinned_exit() {
        let mut rnd = rng(0x0DD5_A11D_1E65_7A1E);
        let (mut same, mut refused) = (0u32, 0u32);
        for round in 0..400usize {
            let (unit, decimals) = if round % 2 == 0 {
                (ATOM, 6)
            } else {
                (1_000_000_000_000_000_000u128, 18)
            };
            let n = [2usize, 3, 7, 30][round % 4];
            let w = weights(&mut rnd, n);
            let s: Vec<Slot> = w
                .iter()
                .map(|&wb| Slot {
                    weight_bps: if rnd(8) == 0 { 0 } else { wb },
                    amount: Uint128::new(rnd(2_000) as u128 * unit / 7 * (rnd(4) as u128).min(1)),
                })
                .collect();
            let total: u128 = s.iter().map(|x| x.amount.u128()).sum();
            if total == 0 {
                continue;
            }
            let names: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
            let (hv, supply) = (
                Uint256::from(total + rnd(1_000) as u128),
                Uint128::new(total),
            );
            let budget = Uint128::new(total * rnd(3) as u128 / 1_000);
            for v in 0..n {
                let lsd = Uint128::new(
                    (s[v].amount.u128() * (1 + rnd(12) as u128) / 10).max(1 + rnd(3_000) as u128),
                );
                for max_fee_bps in [500, BPS] {
                    let l = ImbalanceLimits {
                        lambda: Decimal256::percent([10u64, 100][round % 2]),
                        max_fee_bps,
                        max_rebate_bps: 100,
                        rebates_paused: rnd(4) == 0,
                        min_leg: crate::math::min_removal_leg(decimals),
                    };
                    let hot: Vec<bool> = (0..n).map(|j| j == v).collect();
                    let pinned = plan_burn(&s, &Removal::Spread(&hot), lsd, hv, supply, budget, &l);
                    let split = plan_burn(
                        &s,
                        &Removal::Split {
                            legs: &[(v, BPS)],
                            validators: &names,
                        },
                        lsd,
                        hv,
                        supply,
                        budget,
                        &l,
                    );
                    match (pinned, split) {
                        (Ok(a), Ok(b)) => {
                            assert_eq!(
                                (a.value, a.penalty, a.rebate, a.net, a.removal),
                                (b.value, b.penalty, b.rebate, b.net, b.removal),
                                "round {round}, validator {v}"
                            );
                            same += 1;
                        }
                        // The same refusal, the split's naming its validator.
                        (
                            Err(ContractError::InsufficientDelegation { needed, available }),
                            Err(b),
                        ) => {
                            assert_eq!(
                                b,
                                ContractError::InsufficientLeg {
                                    validator: names[v].clone(),
                                    needed,
                                    available
                                },
                                "round {round}, validator {v}"
                            );
                            refused += 1;
                        }
                        (Err(a), Err(b)) => {
                            assert_eq!(a, b, "round {round}, validator {v}");
                            refused += 1;
                        }
                        (a, b) => panic!("round {round}, validator {v}: pinned {a:?}, split {b:?}"),
                    }
                }
            }
        }
        assert!(
            same > 2_000 && refused > 500,
            "{same} equal plans, {refused} equal refusals"
        );
    }

    /// A leg without the stake for its share refuses the burn, naming the validator that binds,
    /// what its share of the fair payout needs and what it holds.
    #[test]
    fn a_leg_over_its_stake_is_refused_by_name() {
        let s = slots(&[(3_400, 400 * ATOM), (3_300, 30 * ATOM), (3_300, 300 * ATOM)]);
        let names: Vec<String> = ["a", "b", "c"].iter().map(|x| x.to_string()).collect();
        let (hv, supply) = (Uint256::from(730 * ATOM), Uint128::new(730 * ATOM));
        let l = ImbalanceLimits {
            max_fee_bps: BPS,
            rebates_paused: true,
            ..lim(false)
        };
        let plan = |legs: &[(usize, u32)], lsd: u128| {
            plan_burn(
                &s,
                &Removal::Split {
                    legs,
                    validators: &names,
                },
                Uint128::new(lsd),
                hv,
                supply,
                Uint128::zero(),
                &l,
            )
        };
        // 100 at 60 / 40: b's 40 are above the 30 it holds. The fair payout at the split's
        // capacity (75: 30 / 40 %) is still above it, so the refusal quotes that payout's share.
        let err = plan(&[(0, 6_000), (1, 4_000)], 100 * ATOM).unwrap_err();
        let ContractError::InsufficientLeg {
            validator,
            needed,
            available,
        } = &err
        else {
            panic!("{err}")
        };
        assert_eq!(
            (validator.as_str(), *available),
            ("b", Uint128::new(30 * ATOM))
        );
        assert!(
            *needed > *available && *needed <= Uint128::new(40 * ATOM),
            "{needed}"
        );
        assert_eq!(err.to_string(), format!("validator b holds 30000000, its share of the payout needs {needed}: use a smaller amount or another split"));
        // At 75 the split is exactly what b holds, less the penalty: it goes through, b emptied or nearly.
        let ok = plan(&[(0, 6_000), (1, 4_000)], 75 * ATOM).unwrap();
        assert!(ok.removal[1] <= Uint128::new(30 * ATOM) && ok.removal[2].is_zero());
        // A leg on a validator with nothing: its name, and 0.
        let empty = slots(&[(5_000, 100 * ATOM), (5_000, 0)]);
        let err = plan_burn(
            &empty,
            &Removal::Split {
                legs: &[(0, 9_999), (1, 1)],
                validators: &names,
            },
            Uint128::new(ATOM),
            Uint256::from(100 * ATOM),
            Uint128::new(100 * ATOM),
            Uint128::zero(),
            &l,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ContractError::InsufficientLeg {
                validator: "b".into(),
                needed: Uint128::new(100),
                available: Uint128::zero()
            }
        );
        // The first of two legs that bind alike is the one named.
        let even = slots(&[(5_000, 10 * ATOM), (5_000, 10 * ATOM)]);
        let err = plan_burn(
            &even,
            &Removal::Split {
                legs: &[(1, 5_000), (0, 5_000)],
                validators: &names,
            },
            Uint128::new(30 * ATOM),
            Uint256::from(40 * ATOM),
            Uint128::new(40 * ATOM),
            Uint128::zero(),
            &l,
        )
        .unwrap_err();
        assert!(
            matches!(&err, ContractError::InsufficientLeg { validator, .. } if validator == "b"),
            "{err}"
        );
    }

    /// The capacity check is `fair payout > what the split can carry`,
    /// to the unit. A leg that holds exactly its share of the fair payout carries it (the
    /// validator is emptied); one unit of payout more is refused by name.
    #[test]
    fn a_split_that_fits_its_legs_exactly_goes_through() {
        let s = slots(&[(5_000, 400 * ATOM), (5_000, 300 * ATOM)]);
        let names: Vec<String> = ["a", "b"].iter().map(|x| x.to_string()).collect();
        let (hv, supply) = (Uint256::from(700 * ATOM), Uint128::new(700 * ATOM));
        // With a budget and rebates on (the payout's cap is above the legs' capacity either way).
        let l = ImbalanceLimits {
            max_fee_bps: BPS,
            ..lim(false)
        };
        for legs in [
            vec![(1usize, 10_000u32)],
            vec![(0, 5_000), (1, 5_000)],
            vec![(1, 7_500), (0, 2_500)],
        ] {
            // What the split can carry: b's 300 are its share.
            let carried: u128 = legs
                .iter()
                .map(|&(i, bps)| s[i].amount.u128() * 10_000 / bps as u128)
                .min()
                .unwrap();
            let removal: Vec<Uint128> = (0..2)
                .map(|i| {
                    Uint128::new(
                        legs.iter()
                            .find(|l| l.0 == i)
                            .map_or(0, |l| carried * l.1 as u128 / 10_000),
                    )
                })
                .collect();
            assert_eq!(
                (
                    removal.iter().copied().sum::<Uint128>().u128(),
                    removal[1].u128()
                ),
                (carried, 300 * ATOM),
                "{legs:?}"
            );
            let (penalty, rebate) =
                imbalance_delta(&s, &with_changes(&s, &[], &removal).unwrap(), l.lambda);
            assert!(
                !penalty.is_zero() && rebate.is_zero(),
                "{legs:?}: away from the weights"
            );
            // The exit whose fair payout is exactly that: its value is the payout plus the penalty.
            let plan = |lsd: u128| {
                plan_burn(
                    &s,
                    &Removal::Split {
                        legs: &legs,
                        validators: &names,
                    },
                    Uint128::new(lsd),
                    hv,
                    supply,
                    Uint128::new(50 * ATOM),
                    &l,
                )
            };
            let fit = plan(carried + penalty.u128())
                .unwrap_or_else(|e| panic!("{legs:?}: an exact fit refused: {e}"));
            assert_eq!(
                (fit.net.u128(), fit.penalty, fit.rebate.u128(), fit.removal),
                (carried, penalty, 0, removal),
                "{legs:?}"
            );
            // One unit more of value is one unit more of payout than b holds its share of.
            let err = plan(carried + penalty.u128() + 1).unwrap_err();
            let bps = legs.iter().find(|l| l.0 == 1).unwrap().1;
            assert_eq!(
                err,
                ContractError::InsufficientLeg {
                    validator: "b".into(),
                    needed: Uint128::new(carried + 1).multiply_ratio(bps, BPS),
                    available: Uint128::new(300 * ATOM)
                },
                "{legs:?}"
            );
        }
    }

    /// The fee limit and the rebate cap of a burn are measured on the exit's value (`net0`), never on the trial payout the
    /// fixed point is at, so neither moves with the payout it decides.
    #[test]
    fn a_splits_fee_limit_and_rebate_cap_are_on_the_exits_value() {
        let names: Vec<String> = ["a", "b"].iter().map(|x| x.to_string()).collect();
        let s = slots(&[(5_000, 1_000 * ATOM), (5_000, 1_000 * ATOM)]);
        let (hv, supply) = (Uint256::from(2_000 * ATOM), Uint128::new(2_000 * ATOM));
        let one = [(1usize, 10_000u32)];
        let plan = |lsd: u128, budget: u128, l: &ImbalanceLimits| {
            plan_burn(
                &s,
                &Removal::Split {
                    legs: &one,
                    validators: &names,
                },
                Uint128::new(lsd),
                hv,
                supply,
                Uint128::new(budget),
                l,
            )
        };
        // Emptying b costs λ · 1000² / (2 · 1000) = 50: 5 % of the 1 000 it holds, 3.3 % of an exit
        // worth 1 500. Under a limit of 4 % that penalty is within the limit (it is measured on the
        // 1 500), so the refusal is the leg's: b lacks the stake for the 1 450 the exit would pay.
        let (penalty, _) = imbalance_delta(
            &s,
            &slots(&[(5_000, 1_000 * ATOM), (5_000, 0)]),
            lim(false).lambda,
        );
        assert_eq!(penalty.u128(), 50 * ATOM);
        let strict = ImbalanceLimits {
            max_fee_bps: 400,
            rebates_paused: true,
            ..lim(false)
        };
        assert_eq!(
            plan(1_500 * ATOM, 0, &strict).unwrap_err(),
            ContractError::InsufficientLeg {
                validator: "b".into(),
                needed: Uint128::new(1_450 * ATOM),
                available: Uint128::new(1_000 * ATOM)
            }
        );
        // The same on the one refusal a split keeps (`max_fee_bps` = BPS: a penalty above the whole
        // exit): at a steepness of 300 % emptying b costs 1 500, more than the 1 000 paid out there
        // and less than an exit worth 1 900. It is priced (a smaller payout is admissible), not
        // refused for a penalty above the payout.
        let steep = ImbalanceLimits {
            lambda: Decimal256::percent(300),
            max_fee_bps: BPS,
            rebates_paused: true,
            ..lim(false)
        };
        let p = plan(1_900 * ATOM, 0, &steep).unwrap();
        assert!(
            p.net + p.penalty <= Uint128::new(1_900 * ATOM)
                && p.net + p.penalty + Uint128::new(2 * ATOM) > Uint128::new(1_900 * ATOM),
            "{p:?}"
        );
        assert!(p.penalty > p.net, "{p:?}");
        // The rebate: out of an over-weight validator with an ample budget and improvement, exactly
        // `max_rebate_bps` of the exit's value, not of the (larger) payout.
        let over = slots(&[(5_000, 1_000 * ATOM), (5_000, 3_000 * ATOM)]);
        let p = plan_burn(
            &over,
            &Removal::Split {
                legs: &one,
                validators: &names,
            },
            Uint128::new(400 * ATOM),
            Uint256::from(4_000 * ATOM),
            Uint128::new(4_000 * ATOM),
            Uint128::new(1_000 * ATOM),
            &lim(false),
        )
        .unwrap();
        assert_eq!(
            (p.rebate.u128(), p.net.u128(), p.penalty.u128()),
            (4 * ATOM, 404 * ATOM, 0)
        );
    }
}
