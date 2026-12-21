//! Compound and AssertInvariants.
//!
//! **Compound** (anyone, at any time): reads every validator's pending rewards exactly (one
//! `DelegationTotalRewards`, read raw: only the bond denom's amounts are parsed, floored, so a
//! foreign coin donated to a validator's rewards pool can't fail it), takes the fee on them and on the idle rewards not yet through it,
//! claims them all and delegates them to the `default_legs` most under-weight bonded validators
//! at or under the commission maximum. It records a sighting of every weighted validator above
//! the maximum, and starts the cooldown of one seen back at or under it: the commission hold
//! (`valuation::hold_end`) keeps rebates off from the first until the end of the second.
//! The difference between the holders' value after and before goes to the lock, so the rate is
//! continuous and every true-up is released over time.
//!
//! **AssertInvariants** (the last message of every operation): the supply, each delegation
//! against the contract's own accounting, the auto-claims of the operation's delegation changes
//! (locked), and the rate.

use std::str::FromStr;

use cosmwasm_std::{
    Coin, CosmosMsg, Decimal256, DepsMut, DistributionMsg, DistributionQuery, Env, MessageInfo,
    Response, StakingMsg, StdError, StdResult, Storage, Timestamp, Uint128, Uint256,
};
use serde::Deserialize;

use crate::accrual::{claim_true_up, Delta, Lock, Valuation};
use crate::active_set::masks;
use crate::chain;
use crate::error::ContractError;
use crate::math::{allocate_addition, fee_shares, most_underweight_k, rate_not_decreased, BPS};
use crate::msg::MIN_INITIAL_DEPOSIT;
use crate::ops::{assert_msg, begin_op};
use crate::state::{Accounting, Config, ACCOUNTING, BASKET, CONFIG, OP_GUARD, REDEEMS};
use crate::valuation::{self, Snapshot, HOLD_OPEN};

/// The answer of `DelegationTotalRewards`, with the amounts left as text: anyone can donate coins
/// of any denom to a validator's rewards pool, and the typed query reads every one of them as a
/// `Decimal256`, so a foreign coin too large for it would fail the query, and Compound with it.
#[derive(Deserialize)]
struct TotalRewards {
    #[serde(default)]
    rewards: Vec<ValidatorRewards>,
}

#[derive(Deserialize)]
struct ValidatorRewards {
    validator_address: String,
    #[serde(default)]
    reward: Vec<RewardText>,
}

#[derive(Deserialize)]
struct RewardText {
    denom: String,
    amount: String,
}

/// Each validator's exact pending rewards in the snapshot's order: the bond denom's amounts, floored
/// (above `Uint128::MAX`: `Uint128::MAX`). The query is read raw and only the bond denom's amounts
/// are parsed, so no coin of another denom, however large, can fail it.
fn read_pending(deps: &DepsMut, env: &Env, snap: &Snapshot) -> StdResult<Vec<Uint128>> {
    let res: TotalRewards = deps.querier.query(
        &DistributionQuery::DelegationTotalRewards {
            delegator_address: env.contract.address.to_string(),
        }
        .into(),
    )?;
    let mut read = vec![Uint128::zero(); snap.validators.len()];
    for r in res.rewards {
        if let Some(i) = snap.index_of(&r.validator_address) {
            read[i] = r
                .reward
                .iter()
                .filter(|c| c.denom == snap.bond_denom)
                .map(|c| {
                    let amount = Decimal256::from_str(&c.amount)?;
                    Ok(Uint128::try_from(amount.to_uint_floor()).unwrap_or(Uint128::MAX))
                })
                .sum::<StdResult<Uint128>>()?;
        }
    }

    Ok(read)
}

/// Lock a gain, or take a loss from the lock; returns the part of a loss the lock didn't cover.
fn book(lock: &mut Lock, now: Timestamp, delta: Delta, release_s: u64) -> Uint128 {
    match delta {
        Delta::Gain(x) => {
            if !x.is_zero() {
                lock.add(now, x, release_s);
            }
            Uint128::zero()
        }
        Delta::Loss(x) => x - lock.take(now, x),
    }
}

/// A true-up is released over the whole time since the last Compound (at least `floor_s`): after
/// a long gap without one, an entrant can't capture the gap's rewards over a short window.
pub fn release_s(acc: &Accounting, floor_s: u64, now: Timestamp) -> u64 {
    floor_s.max(now.seconds().saturating_sub(acc.last_compound.seconds()))
}

/// The `Delta` from a value `before` to one `after`: a `Gain` or a `Loss` of the difference, clamped
/// to `Uint128::MAX`.
fn value_delta(before: Uint256, after: Uint256) -> Delta {
    let clamp = |v: Uint256| Uint128::try_from(v).unwrap_or(Uint128::MAX);
    if after >= before {
        Delta::Gain(clamp(after - before))
    } else {
        Delta::Loss(clamp(before - after))
    }
}

/// `Compound` (SPEC §3): claims every validator's rewards, takes `fee_bps` of them and of the idle
/// rewards not yet through the fee, delegates the rest to the most under-weight mintable validators,
/// mints the fee, locks the holders' gain, and records the jail and commission-hold sightings. The
/// last message is `AssertInvariants`.
pub fn compound(mut deps: DepsMut, env: Env) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let booked = begin_op(&mut deps, &cfg)?;

    let now = env.block.time;
    let mut acc = ACCOUNTING.load(deps.storage)?;
    let p = &cfg.params;
    let (snap, synced) = valuation::load_op(&mut deps, &env, &cfg, &acc, Uint128::zero())?;
    let value_before = snap.holders_value();
    let n = snap.validators.len();

    // 1. Exact readings, and the fee on everything not through it yet.
    let read = read_pending(&deps, &env, &snap)?;
    let claimed: Uint128 = read.iter().copied().sum();
    let rewards = claimed + snap.unfeed;
    let fee_value = rewards.multiply_ratio(cfg.fee_bps, BPS);

    // 2. Every validator is claimed; the delegation targets are the `default_legs` most
    // under-weight bonded ones at or under the commission maximum. The jail clocks read the
    // bonded set (a validator above the maximum opens no jail record).
    let (bonded, mintable) = masks(&deps.querier, &snap, p.max_validator_commission)?;
    let dset = most_underweight_k(&snap.slots, &mintable, p.default_legs as usize);
    let available = snap.idle + claimed;
    // A reward withdrawal can pay one unit less than the query reports (truncation against the
    // validator's outstanding rewards): hold back one unit per withdrawal so the delegations
    // can't overdraw. The margin stays idle, marked as through the fee, and is delegated next time.
    let margin = Uint128::new(read.iter().filter(|r| !r.is_zero()).count() as u128).min(available);

    // 3. Allocation over the delegation targets. None (every weighted validator out of the set or
    // above the commission maximum): the rewards are still claimed and fee'd, and stay idle,
    // through the fee, in the holders' value, until a Compound finds a target.
    let to_delegate = available - margin;
    let alloc = if to_delegate.is_zero() || !dset.iter().any(|&d| d) {
        vec![Uint128::zero(); n]
    } else {
        allocate_addition(&snap.slots, &dset, to_delegate)?
    };
    let delegated_now: Uint128 = alloc.iter().copied().sum();
    let idle_after = available - delegated_now;

    // 4. The value after, the true-up into the lock, and the fee shares priced on it.
    let total_after = Uint256::from(snap.delegated() + available)
        .saturating_sub(Uint256::from(snap.budget))
        .saturating_sub(Uint256::from(snap.locked));
    let holders_after = total_after.saturating_sub(Uint256::from(fee_value));

    let mut lock = snap.lock;
    let uncovered = book(
        &mut lock,
        now,
        value_delta(value_before, holders_after),
        release_s(&acc, p.release_floor_s, now),
    );
    // The total value after the true-up is locked: the fee shares are priced on it.
    let value_after = (total_after + Uint256::from(snap.locked))
        .saturating_sub(Uint256::from(lock.remaining(now)));
    let fee_minted = fee_shares(snap.supply, value_after, fee_value)?;

    // 5. Messages: withdraw-only claims first, then delegations ordered by surplus (pending −
    // allocation), largest first, so every MsgDelegate is covered by what's claimed so far.
    let mut msgs: Vec<CosmosMsg> = vec![];
    for i in 0..n {
        if alloc[i].is_zero() && !read[i].is_zero() {
            msgs.push(
                DistributionMsg::WithdrawDelegatorReward {
                    validator: snap.validators[i].clone(),
                }
                .into(),
            );
        }
    }

    let mut order: Vec<usize> = (0..n).filter(|&i| !alloc[i].is_zero()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(read[i].u128() as i128 - alloc[i].u128() as i128));
    let withdraw_only: Vec<usize> = (0..n).filter(|&i| alloc[i].is_zero()).collect();
    let mut running = snap.idle.u128() as i128
        + withdraw_only
            .iter()
            .map(|&i| read[i].u128() as i128)
            .sum::<i128>();
    let mut short = withdraw_only
        .iter()
        .filter(|&&i| !read[i].is_zero())
        .count() as i128;

    for &i in &order {
        running += read[i].u128() as i128 - alloc[i].u128() as i128;
        if !read[i].is_zero() {
            short += 1;
        }

        if running < short {
            return Err(
                StdError::generic_err("compound ordering would overdraw the balance").into(),
            );
        }

        msgs.push(
            StakingMsg::Delegate {
                validator: snap.validators[i].clone(),
                amount: Coin::new(alloc[i], &snap.bond_denom),
            }
            .into(),
        );
    }

    if !fee_minted.is_zero() {
        msgs.push(chain::mint(
            env.contract.address.as_str(),
            &cfg.denom,
            fee_minted,
            cfg.fee_recipient.as_str(),
        ));
    }

    // 6. The delegations' accounting, and a sighting for every jail record: its clocks advance,
    // it may clear.
    for (v, a) in snap.validators.iter().zip(&alloc) {
        if !a.is_zero() {
            BASKET.update(deps.storage, v, |s| -> StdResult<_> {
                let mut s = s.ok_or_else(|| StdError::generic_err("missing validator"))?;
                s.expected += *a;
                Ok(s)
            })?;
        }
    }

    let [jail_probation, jail_cleared, jail_resumed] = crate::jail::observe_all(
        deps.storage,
        &snap.validators,
        &bonded,
        now,
        crate::jail::Clock::of(p),
    )?;

    // 7. The commission hold, from the same reading: a weighted validator bonded above the
    // maximum keeps rebates off; one seen back at or under it, until the cooldown after now.
    let (above_max, hold_started) = sight_above_max(
        deps.storage,
        &snap,
        &bonded,
        &mintable,
        now,
        p.rebate_cooldown_s,
    )?;

    acc.minted += fee_minted;
    acc.imbalance_budget = snap.budget;
    acc.lock = lock;
    acc.last_compound = now;
    // What stays idle has been through the fee: only idle above it is new rewards.
    acc.last_idle_after_fees = idle_after;
    ACCOUNTING.save(deps.storage, &acc)?;

    Ok(Response::new()
        .add_attribute("action", "compound")
        .add_attributes(booked)
        .add_attributes(synced)
        .add_attributes(jail_probation.into_iter().map(|v| ("jail_probation", v)))
        .add_attributes(jail_cleared.into_iter().map(|v| ("jail_cleared", v)))
        .add_attributes(jail_resumed.into_iter().map(|v| ("jail_resumed", v)))
        .add_attributes(above_max.into_iter().map(|v| ("above_max_commission", v)))
        .add_attributes(
            hold_started
                .into_iter()
                .map(|v| ("commission_hold_started", v)),
        )
        .add_attribute("rewards", rewards)
        .add_attribute("delegated", delegated_now)
        .add_attribute("fee", fee_value)
        .add_attribute("fee_minted", fee_minted)
        .add_attribute("locked", acc.lock.remaining(now))
        .add_attribute("estimate_shortfall_uncovered", uncovered)
        .add_messages(msgs)
        .add_message(assert_msg(&env, value_before, snap.supply, None)?))
}

/// Record the sighting of every weighted validator bonded but above the commission maximum
/// (`ValidatorState::above_max_seen_at`: the hold is open), and close the open sighting of every
/// weighted one now mintable (bonded, at or under the maximum): its hold ends `cooldown_s` from
/// now (`ValidatorState::hold_until`). Returns both lists. A validator out of the bonded set is
/// left as it is (its commission is not read). Nothing is read or written unless a validator is
/// above the maximum or a hold is open (`Snapshot::hold_until`).
fn sight_above_max(
    storage: &mut dyn Storage,
    snap: &Snapshot,
    bonded: &[bool],
    mintable: &[bool],
    now: Timestamp,
    cooldown_s: u64,
) -> StdResult<(Vec<String>, Vec<String>)> {
    let (mut seen, mut started) = (vec![], vec![]);
    let open = snap.hold_until == Some(HOLD_OPEN);

    for (i, v) in snap.validators.iter().enumerate() {
        if snap.slots[i].weight_bps == 0 || !bonded[i] || (mintable[i] && !open) {
            continue;
        }

        let mut s = BASKET.load(storage, v)?;
        if !mintable[i] {
            s.above_max_seen_at = Some(now);
            s.hold_until = None;
            seen.push(v.clone());
        } else if s.above_max_seen_at.take().is_some() {
            s.hold_until = Some(now.plus_seconds(cooldown_s));
            started.push(v.clone());
        } else {
            continue;
        }
        BASKET.save(storage, v, &s)?;
    }
    Ok((seen, started))
}

/// The fee on the idle rewards not yet through it (`U`), taken now as a Compound would, minted to
/// the current fee recipient; the operation closes with `AssertInvariants`. Run before a fee
/// change, so the change moves no rate: the new fee applies to the rewards read from then on.
pub fn settle_fee(mut deps: DepsMut, env: &Env, cfg: &Config) -> Result<Response, ContractError> {
    let booked = begin_op(&mut deps, cfg)?;

    let mut acc = ACCOUNTING.load(deps.storage)?;
    let (snap, synced) = valuation::load_op(&mut deps, env, cfg, &acc, Uint128::zero())?;
    let value_before = snap.holders_value();
    let fee_value = snap.unfeed.multiply_ratio(cfg.fee_bps, BPS);

    let value_after = Valuation {
        unfeed: Uint128::zero(),
        ..snap.valuation()
    }
    .holders_value();

    let fee_minted = fee_shares(snap.supply, value_after, fee_value)?;

    acc.minted += fee_minted;
    acc.imbalance_budget = snap.budget;
    acc.lock = snap.lock;
    acc.last_idle_after_fees = snap.idle;
    ACCOUNTING.save(deps.storage, &acc)?;

    let mut res = Response::new()
        .add_attributes(booked)
        .add_attributes(synced)
        .add_attribute("fee", fee_value)
        .add_attribute("fee_minted", fee_minted);

    if !fee_minted.is_zero() {
        res = res.add_message(chain::mint(
            env.contract.address.as_str(),
            &cfg.denom,
            fee_minted,
            cfg.fee_recipient.as_str(),
        ));
    }

    Ok(res.add_message(assert_msg(env, value_before, snap.supply, None)?))
}

/// `AssertInvariants` (SPEC §4), the last message of every operation: the contract itself only. It
/// releases the operation guard and checks the supply, the delegations against the books, the rate
/// and the dead shares; any mismatch fails the message, and so reverts the whole transaction.
pub fn assert_invariants(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    value_before: Uint256,
    supply_before: Uint128,
    idle_before: Option<Uint128>,
) -> Result<Response, ContractError> {
    if info.sender != env.contract.address {
        return Err(ContractError::Unauthorized {});
    }

    let now = env.block.time;
    crate::state::BURN_OUT.remove(deps.storage);
    let cfg = CONFIG.load(deps.storage)?;
    let mut acc: Accounting = ACCOUNTING.load(deps.storage)?;
    let mut snap = valuation::load(deps.as_ref(), &env, &cfg, &acc, Uint128::zero())?;
    OP_GUARD.remove(deps.storage);
    // The budget above the cap of the delegations after the operation (a burn's, a penalty's)
    // moves to the lock, as at an operation's start.
    acc.imbalance_budget = snap.budget;
    acc.lock = snap.lock;

    let mut res = Response::new().add_attribute("action", "assert_invariants");

    // 1. Supply.
    let expected_supply = acc.minted.checked_sub(acc.burned)?;
    if snap.supply != expected_supply {
        return Err(ContractError::Invariant(format!(
            "supply {} != minted - burned {}",
            snap.supply, expected_supply
        )));
    }

    // 2. The auto-claims of the operation's delegation changes: rewards that were not in the
    // holders' value, locked.
    let mut uncovered = Uint128::zero();
    if let Some(before) = idle_before {
        let claimed = snap.idle.checked_sub(before).map_err(|_| {
            ContractError::Invariant(format!("idle fell from {before} to {}", snap.idle))
        })?;

        let release = release_s(&acc, cfg.params.release_floor_s, now);
        uncovered = book(
            &mut acc.lock,
            now,
            claim_true_up(claimed, snap.fee_rate),
            release,
        );

        snap.locked = acc.lock.remaining(now);
        if !claimed.is_zero() {
            res = res.add_attribute("auto_claimed", claimed);
        }
    }

    // 3. Per validator: the books are the chain's delegation at the operation's start
    // (`valuation::load_op`) plus the operation's own changes, so the delegation now matches them
    // within rounding, either way (nothing outside the operation runs in between: a slash is seen
    // at the start of the next one). Re-sync.
    //
    // Upward, 1 more per LSM share of the validator redeemed (`REDEEMS`): a redeem unbonds the
    // share's record, which truncates and leaves a fraction of a unit in the validator when its
    // tokens/shares ratio is not 1; the contract's part of it raises its delegation above the
    // reply's amount it booked, by up to 1 per redeem. A `MintFromLsm` of 3 shares or more of
    // one such validator could otherwise go past the tolerance.
    let tol = Uint128::new(2);
    for (i, v) in snap.validators.iter().enumerate() {
        let actual = snap.slots[i].amount;

        let expected = snap.expected[i];
        let redeems = match REDEEMS.may_load(deps.storage, v)? {
            Some(n) => {
                REDEEMS.remove(deps.storage, v);
                n
            }
            None => 0,
        };
        if actual > expected + tol + Uint128::from(redeems) {
            return Err(ContractError::Invariant(format!(
                "delegation to {v} is {actual}, above the expected {expected}"
            )));
        }

        if actual + tol < expected {
            return Err(ContractError::Invariant(format!(
                "delegation to {v} is {actual}, below the expected {expected}"
            )));
        }

        if actual != expected {
            BASKET.update(deps.storage, v, |s| -> StdResult<_> {
                let mut s = s.ok_or_else(|| StdError::generic_err("missing validator"))?;
                s.expected = actual;
                Ok(s)
            })?;
        }

        // Drop validators that left the basket once fully drained (their pending rewards were
        // claimed with the last of their delegation).
        if snap.slots[i].weight_bps == 0 && actual.is_zero() {
            BASKET.remove(deps.storage, v);
        }
    }
    ACCOUNTING.save(deps.storage, &acc)?;

    // 4. The rate never decreases for existing holders (a loss the lock couldn't cover, only
    // from a bug or a chain change, is reported instead).
    let tolerance = Uint128::new(2 * snap.validators.len() as u128 + 2);
    let value = snap.holders_value();
    if !rate_not_decreased(
        value_before,
        supply_before,
        value + Uint256::from(uncovered),
        snap.supply,
        tolerance,
    ) {
        return Err(ContractError::Invariant(format!(
            "exchange rate decreased: {value_before}/{supply_before} -> {value}/{}",
            snap.supply
        )));
    }

    // 5. The dead shares minted at instantiate are in the contract's own balance.
    let own = deps
        .querier
        .query_balance(&env.contract.address, &cfg.denom)?
        .amount;
    if own < Uint128::new(MIN_INITIAL_DEPOSIT) {
        return Err(ContractError::Invariant(format!(
            "own balance {own} below the dead shares"
        )));
    }

    Ok(res)
}
