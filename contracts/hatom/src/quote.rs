//! The rules a mint or a burn is priced under, over a `Snapshot`: shared by the execution and the
//! simulations, so a simulation is the execution's own pricing.

use cosmwasm_std::{QuerierWrapper, Timestamp, Uint128};

use crate::active_set::mintable_mask;
use crate::error::ContractError;
use crate::math::{
    allocate_addition, most_overweight_k, most_underweight_k, value_for_shares, ImbalanceLimits,
    BPS,
};
use crate::msg::{BasketEntry, Params, MAX_FANOUT_LEGS};
use crate::pricing::{self, plan_burn, Removal};
use crate::state::Accounting;
use crate::valuation::Snapshot;

/// The fan-out of a default mint or burn: `max_legs` (clamped to the params' maximum, itself
/// never above `MAX_FANOUT_LEGS`), else `default_legs`.
pub fn legs(params: &Params, max_legs: Option<u32>) -> usize {
    max_legs
        .unwrap_or(params.default_legs)
        .clamp(1, params.max_legs.clamp(1, MAX_FANOUT_LEGS)) as usize
}

/// Rebates are off during the cooldown after a basket change, while a jail record has served
/// half the removal delay, during a commission hold (`valuation::hold_end`: from a Compound that
/// saw a weighted validator above the commission maximum until `rebate_cooldown_s` after the first
/// Compound that sees it back at or under it; no gap in Compounds ends it), and while any weighted validator is not mintable (`mintable`:
/// `active_set::mintable_mask`, live, reported or not):
/// - out of the bonded set: `ReportJailed` may remove it and change the weights, so a rebate
///   earned now under the old ones could be undone for free after the removal;
/// - bonded but above the commission maximum: mints, deposits and Compound add no stake to it, so
///   its share drifts under its weight at no one's charge, and a rebate would pay anyone for
///   "rebalancing" a gap the contract itself is creating, out of the pool other users filled. The
///   hold keeps them off until the cooldown after a Compound has seen it back under: otherwise the first
///   to fill the gap (the validator's operator, toggling its commission, among others) would be
///   paid the pool for it.
pub fn rebates_paused(
    acc: &Accounting,
    now: Timestamp,
    snap: &Snapshot,
    mintable: &[bool],
) -> bool {
    stored_pause(acc, now, snap) || weighted_out(snap, mintable)
}

/// The part of the pause that needs no reading of the active set.
pub fn stored_pause(acc: &Accounting, now: Timestamp, snap: &Snapshot) -> bool {
    now < acc.rebates_paused_until || snap.record_pause || snap.hold_until.is_some_and(|t| now < t)
}

/// Whether a weighted validator is not mintable (out of the bonded set or above the commission
/// maximum).
pub fn weighted_out(snap: &Snapshot, mintable: &[bool]) -> bool {
    snap.slots
        .iter()
        .zip(mintable)
        .any(|(s, &m)| s.weight_bps > 0 && !m)
}

/// The imbalance limits under the rebate pause as it stands (`rebates_paused`).
pub fn limits(
    params: &Params,
    acc: &Accounting,
    now: Timestamp,
    snap: &Snapshot,
    mintable: &[bool],
) -> ImbalanceLimits {
    pricing::limits(params, rebates_paused(acc, now, snap, mintable))
}

/// The basket index of `validator` when it is mintable: in the basket with a weight above 0 (else
/// `NotInBasket`), and bonded and at or under the commission maximum (`mintable[i]`, from
/// `active_set::mintable_mask`; else `NotBonded`). A pinned mint and an LSM deposit are refused for
/// any other.
pub fn ensure_mintable(
    snap: &Snapshot,
    mintable: &[bool],
    validator: &str,
) -> Result<usize, ContractError> {
    let i = snap
        .index_of(validator)
        .filter(|&i| snap.slots[i].weight_bps > 0)
        .ok_or_else(|| ContractError::NotInBasket(validator.to_string()))?;

    if !mintable[i] {
        return Err(ContractError::NotBonded(validator.to_string()));
    }

    Ok(i)
}

/// A default mint's allocation: `amount` water-filled over the `k` most under-weight `mintable`
/// validators (bonded, at or under the commission maximum: `active_set::masks`), so the
/// imbalance fee stays ~0 for small mints and the fan-out is capped. Refused when no weighted
/// validator is mintable.
pub fn default_mint(
    snap: &Snapshot,
    mintable: &[bool],
    k: usize,
    amount: Uint128,
) -> Result<Vec<Uint128>, ContractError> {
    let targets = most_underweight_k(&snap.slots, mintable, k);
    if !targets.contains(&true) {
        return Err(ContractError::NoMintTarget {});
    }

    Ok(allocate_addition(&snap.slots, &targets, amount)?)
}

/// `plan_burn` under the rebate pause, refusing a penalty above `max_fee_bps`. The active set
/// (`active_set::mintable_mask`) costs gas and only matters to a burn that would pay a rebate, so it
/// is asked only then; `out` keeps whether a weighted validator is not mintable once it was asked (one
/// reading for all the stages of an exit).
#[allow(clippy::too_many_arguments)]
fn plan_stage(
    querier: &QuerierWrapper,
    params: &Params,
    max_fee_bps: u32,
    acc: &Accounting,
    now: Timestamp,
    snap: &Snapshot,
    out: &mut Option<bool>,
    removal: &Removal,
    lsd_amount: Uint128,
) -> Result<pricing::BurnPlan, ContractError> {
    let holders_value = snap.holders_value();
    let run = |paused: bool| {
        let limits = ImbalanceLimits {
            max_fee_bps,
            ..pricing::limits(params, paused)
        };
        plan_burn(
            &snap.slots,
            removal,
            lsd_amount,
            holders_value,
            snap.supply,
            snap.budget,
            &limits,
        )
    };

    if stored_pause(acc, now, snap) {
        return run(true);
    }

    let unpaused = run(false);
    if matches!(&unpaused, Ok(p) if p.rebate.is_zero()) {
        return unpaused;
    }

    let is_out = match *out {
        Some(o) => o,
        None => weighted_out(
            snap,
            &mintable_mask(querier, snap, params.max_validator_commission)?,
        ),
    };

    *out = Some(is_out);
    if is_out {
        run(true)
    } else {
        unpaused
    }
}

/// The most validators a widened exit takes from (`plan_exit`), more only to cover its amount:
/// the fan-out maximum, and the most legs of a caller's split (`parse_split`). Each leg is a
/// `MsgTokenizeShares`, which costs a lot of gas: 50 legs fit in a Hub block, the whole of the
/// largest basket would not.
pub const MAX_EXIT_LEGS: usize = MAX_FANOUT_LEGS as usize;

/// The contract's own plan of a burn (`split: None`) over `candidates` (the validators it holds
/// stake with): the `k` most over-weight of them (`most_overweight_k`). When that plan's penalty
/// is above `max_fee_bps`, the exit is not refused (a fee limit of 0 with one leg would refuse
/// every exit): it is planned again over twice as many, and so on up
/// to every candidate or `MAX_EXIT_LEGS` of them, and the first plan within the limit is taken
/// (never a wider one than needed: each leg costs gas). The widest stage is refused only for a
/// penalty above its whole amount, so no reported value refuses it.
///
/// On a basket of `MAX_EXIT_LEGS` validators or fewer the widest stage is the whole basket, and
/// the penalty there is rounding (the water-filled removal never raises the imbalance beyond it).
/// On a larger one it is the `MAX_EXIT_LEGS` most over-weight: its exact penalty is charged,
/// small (on a balanced basket of `n`, for a burn of a share `f` of the pool, about
/// `λ · (1/50 − 1/n) · f / (1 − f)` of the amount) and never refused.
///
/// The penalty charged is always the exact imbalance difference of the removal made: only the
/// refusal goes. Returns the plan and the number of validators its stage could take from when the
/// exit was widened past `k`.
#[allow(clippy::too_many_arguments)]
pub fn plan_exit(
    querier: &QuerierWrapper,
    params: &Params,
    acc: &Accounting,
    now: Timestamp,
    snap: &Snapshot,
    candidates: &[bool],
    k: usize,
    lsd_amount: Uint128,
) -> Result<(pricing::BurnPlan, Option<usize>), ContractError> {
    let mut out = None;
    let max_fee_bps = params.imbalance.max_fee_bps;

    let count = |m: &[bool]| m.iter().filter(|x| **x).count();
    let all = count(candidates);
    let need = burn_need(params, snap, lsd_amount);

    let k = k.clamp(1, MAX_EXIT_LEGS);
    let mut legs = k;

    loop {
        let mask = most_overweight_k(&snap.slots, candidates, legs, need);
        let widest = legs >= MAX_EXIT_LEGS || count(&mask) >= all;
        let cap = if widest {
            max_fee_bps.max(BPS)
        } else {
            max_fee_bps
        };

        match plan_stage(
            querier,
            params,
            cap,
            acc,
            now,
            snap,
            &mut out,
            &Removal::Spread(&mask),
            lsd_amount,
        ) {
            Err(ContractError::ImbalanceTooHigh { .. }) if !widest => {
                legs = (legs * 2).min(MAX_EXIT_LEGS)
            }
            r => return Ok((r?, (legs > k).then(|| count(&mask)))),
        }
    }
}

/// A caller's split as (basket index, bps of the payout): 1 to `MAX_EXIT_LEGS` legs, each a
/// validator of the basket, once, with a share of 1 bps at least, the shares summing to `BPS`
/// (the basket's own rule for its weights). Not checked: that a validator holds the stake for its
/// leg (`plan_burn` refuses that with its name).
pub fn parse_split(
    snap: &Snapshot,
    split: &[BasketEntry],
) -> Result<Vec<(usize, u32)>, ContractError> {
    if split.is_empty() || split.len() > MAX_EXIT_LEGS {
        return Err(ContractError::InvalidSplit("1 to 50 legs"));
    }

    let mut legs: Vec<(usize, u32)> = Vec::with_capacity(split.len());
    let mut sum = 0u64;
    for l in split {
        let i = snap
            .index_of(&l.validator)
            .ok_or_else(|| ContractError::NotInBasket(l.validator.clone()))?;

        for &(j, _) in &legs {
            if j == i {
                return Err(ContractError::InvalidSplit("a validator twice"));
            }
        }

        if l.weight_bps == 0 {
            return Err(ContractError::InvalidSplit("a share of 0"));
        }

        sum += l.weight_bps as u64;
        legs.push((i, l.weight_bps));
    }

    if sum != BPS as u64 {
        return Err(ContractError::InvalidSplit("shares must sum to 10000"));
    }
    Ok(legs)
}

/// The caller's split (`Burn { split }`): the fair payout of the moment, taken in the stated
/// shares. Priced under the rebate pauses as every exit, and never refused for its penalty (the
/// caller's `min_out` is the guard): the exact penalty is charged, and only one above the whole
/// payout is refused, as at the default plan's widest stage (`plan_exit`). The legs are bounded by
/// `MAX_EXIT_LEGS` alone, not by the params' `max_legs`.
#[allow(clippy::too_many_arguments)]
pub fn plan_split(
    querier: &QuerierWrapper,
    params: &Params,
    acc: &Accounting,
    now: Timestamp,
    snap: &Snapshot,
    split: &[BasketEntry],
    lsd_amount: Uint128,
) -> Result<pricing::BurnPlan, ContractError> {
    let legs = parse_split(snap, split)?;
    let removal = Removal::Split {
        legs: &legs,
        validators: &snap.validators,
    };
    plan_stage(
        querier, params, BPS, acc, now, snap, &mut None, &removal, lsd_amount,
    )
}

/// A burn's upper payout (value + the largest rebate): the coverage the K cap extends to.
pub fn burn_need(params: &Params, snap: &Snapshot, lsd_amount: Uint128) -> Uint128 {
    let v = value_for_shares(lsd_amount, snap.holders_value(), snap.supply).unwrap_or_default();
    v + v.multiply_ratio(params.imbalance.max_rebate_bps, BPS)
}
