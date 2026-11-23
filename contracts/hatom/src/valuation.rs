//! Point-in-time valuation of the contract: one `AllDelegations`, the bond-denom balance, the
//! supply and storage. No rewards query: pending rewards count from the Compound that claims them
//! (`accrual`).

use cosmwasm_std::{
    Attribute, Decimal256, Deps, DepsMut, Env, Order, StdResult, Timestamp, Uint128, Uint256,
};

use crate::accrual::{Lock, Valuation};
use crate::compound::release_s;
use crate::math::{Slot, BPS};
use crate::msg::Params;
use crate::state::{Accounting, Config, ValidatorState, BASKET};

fn secs(from: Timestamp, to: Timestamp) -> u64 {
    to.seconds().saturating_sub(from.seconds())
}

pub struct Snapshot {
    pub bond_denom: String,
    /// The basket, ascending, with the validators being removed (weight 0).
    pub validators: Vec<String>,
    /// Actual delegations (tokens) with target weights.
    pub slots: Vec<Slot>,
    pub expected: Vec<Uint128>,
    /// The holders' idle bond denom: the balance minus the operation's own funds.
    pub idle: Uint128,
    pub unfeed: Uint128,
    pub supply: Uint128,
    /// The imbalance budget, at most `budget_cap_bps` of the delegations: the stored budget above
    /// it is in `lock` (`cap_budget`).
    pub budget: Uint128,
    /// The fee rate on rewards not yet through the fee.
    pub fee_rate: Decimal256,
    /// The lock with the budget's excess added: what an operation now stores.
    pub lock: Lock,
    /// `Lk(now)`, of `lock`.
    pub locked: Uint128,
    /// A jail record has served half the removal delay: rebates are off.
    pub record_pause: bool,
    /// The latest end of a weighted validator's commission hold (`hold_end`; `HOLD_OPEN` while a
    /// sighting above the maximum is open): rebates are off before it.
    pub hold_until: Option<Timestamp>,
}

impl Snapshot {
    pub fn delegated(&self) -> Uint128 {
        self.slots.iter().map(|s| s.amount).sum()
    }

    pub fn valuation(&self) -> Valuation {
        Valuation {
            delegated: self.delegated(),
            idle: self.idle,
            unfeed: self.unfeed,
            fee_rate: self.fee_rate,
            budget: self.budget,
            locked: self.locked,
        }
    }

    /// `D + (idle − U) + U·(1 − f) − budget − Lk`.
    pub fn holders_value(&self) -> Uint256 {
        self.valuation().holders_value()
    }

    /// The holders' value per unit of the LST; 1 while the supply is 0.
    pub fn exchange_rate(&self) -> Decimal256 {
        if self.supply.is_zero() {
            return Decimal256::one();
        }
        Decimal256::from_ratio(self.holders_value(), self.supply)
    }

    pub fn index_of(&self, validator: &str) -> Option<usize> {
        self.validators.iter().position(|v| v == validator)
    }
}

/// The stored budget above `budget_cap_bps` of `delegated` moves to the lock, released as a
/// true-up is (`compound::release_s`); returns the budget and the lock after the move. The holders'
/// value is the same before and after it (as with the whole stored budget subtracted), so a fall of
/// the delegations (a burn, a slash) releases the excess to the holders over time, never at once.
pub fn cap_budget(
    acc: &Accounting,
    delegated: Uint128,
    p: &Params,
    now: Timestamp,
) -> (Uint128, Lock) {
    let cap = delegated.multiply_ratio(p.imbalance.budget_cap_bps, BPS);
    let excess = acc.imbalance_budget.saturating_sub(cap);
    let mut lock = acc.lock;

    if !excess.is_zero() {
        lock.add(now, excess, release_s(acc, p.release_floor_s, now));
    }
    (acc.imbalance_budget - excess, lock)
}

/// The snapshot now. `exclude_idle`: bond denom that arrived in `info.funds` and isn't part of
/// the pool yet.
pub fn load(
    deps: Deps,
    env: &Env,
    cfg: &Config,
    acc: &Accounting,
    exclude_idle: Uint128,
) -> StdResult<Snapshot> {
    Ok(read(deps, env, cfg, acc, exclude_idle)?.0)
}

/// The snapshot at the start of an operation, with every validator's books (`expected`) re-synced
/// to the chain's delegation it read: what changed since the last operation is the chain's, not
/// the contract's. A rise (rounding dust of other delegators' unbonds, tokenizes and redelegations
/// on a validator whose tokens/shares ratio is not 1) is accepted whatever its size
/// (`drift_validator`, `drift_amount`); a fall is a slash (`slashed_validator`, `slashed_amount`).
/// The value already counts the chain's delegation: the books change, not the price. Only a
/// record that differs is written. `AssertInvariants` then checks the operation's own changes
/// against these figures.
pub fn load_op(
    deps: &mut DepsMut,
    env: &Env,
    cfg: &Config,
    acc: &Accounting,
    exclude_idle: Uint128,
) -> StdResult<(Snapshot, Vec<Attribute>)> {
    let (mut snap, states) = read(deps.as_ref(), env, cfg, acc, exclude_idle)?;
    let mut attrs = vec![];

    for (i, mut state) in states.into_iter().enumerate() {
        let (actual, books) = (snap.slots[i].amount, snap.expected[i]);
        if actual == books {
            continue;
        }

        let v = &snap.validators[i];
        if actual > books {
            attrs.push(Attribute::new("drift_validator", v));
            attrs.push(Attribute::new("drift_amount", (actual - books).to_string()));
        } else {
            attrs.push(Attribute::new("slashed_validator", v));
            attrs.push(Attribute::new(
                "slashed_amount",
                (books - actual).to_string(),
            ));
        }

        state.expected = actual;
        BASKET.save(deps.storage, v, &state)?;
        snap.expected[i] = actual;
    }

    Ok((snap, attrs))
}

/// The snapshot, with the basket's records in its order.
fn read(
    deps: Deps,
    env: &Env,
    cfg: &Config,
    acc: &Accounting,
    exclude_idle: Uint128,
) -> StdResult<(Snapshot, Vec<ValidatorState>)> {
    let me = &env.contract.address;
    let now = env.block.time;
    let basket = BASKET
        .range(deps.storage, None, None, Order::Ascending)
        .collect::<StdResult<Vec<_>>>()?;

    let bond_denom = deps.querier.query_bonded_denom()?;
    let mut delegations: std::collections::HashMap<String, Uint128> = deps
        .querier
        .query_all_delegations(me)?
        .into_iter()
        .filter(|d| d.amount.denom == bond_denom)
        .map(|d| (d.validator, d.amount.amount))
        .collect();

    let clock = Clock::of(&cfg.params);
    let (mut validators, mut slots, mut expected, mut states) = (vec![], vec![], vec![], vec![]);
    let mut record_pause = false;
    let mut hold_until: Option<Timestamp> = None;

    for (validator, state) in basket {
        record_pause |= half_served(&state, now, clock);
        hold_until = hold_until.max(hold_end(&state));
        slots.push(Slot {
            weight_bps: state.weight_bps,
            amount: delegations.remove(&validator).unwrap_or_default(),
        });
        expected.push(state.expected);
        validators.push(validator);
        states.push(state);
    }

    let idle = deps
        .querier
        .query_balance(me, &bond_denom)?
        .amount
        .saturating_sub(exclude_idle);

    let unfeed = idle.saturating_sub(acc.last_idle_after_fees);
    let supply = deps.querier.query_supply(&cfg.denom)?.amount;
    let delegated: Uint128 = slots.iter().map(|s| s.amount).sum();
    let (budget, lock) = cap_budget(acc, delegated, &cfg.params, now);

    let snap = Snapshot {
        bond_denom,
        validators,
        slots,
        expected,
        idle,
        unfeed,
        supply,
        budget,
        fee_rate: Decimal256::from_ratio(cfg.fee_bps, BPS),
        lock,
        locked: lock.remaining(now),
        record_pause,
        hold_until,
    };

    Ok((snap, states))
}

// ---------------------------------------------------------------------------
// The jail clock and the commission hold: what the valuation needs of them (the rebate pause).

/// The jail clock's lengths, from the params.
#[derive(Clone, Copy)]
pub struct Clock {
    pub delay_s: u64,
    pub probation_s: u64,
    pub unsighted_cap_s: u64,
}

impl Clock {
    pub fn of(p: &Params) -> Self {
        Clock {
            delay_s: p.jail_removal_delay_s(),
            probation_s: p.jail_probation_s(),
            unsighted_cap_s: p.jail_unsighted_cap_s(),
        }
    }
}

/// The removal delay of `s`'s record: the larger of the delay it opened under and the current
/// one (a later change never shortens an open record).
pub fn delay_of(s: &ValidatorState, c: Clock) -> u64 {
    s.delay_s.max(c.delay_s)
}

/// The end of a commission hold still open: no `Compound` has seen the validator back at or under
/// the maximum yet. Later than any block time.
pub const HOLD_OPEN: Timestamp = Timestamp::from_nanos(u64::MAX);

/// The end of `s`'s commission hold: `HOLD_OPEN` while a sighting above the commission maximum is
/// open (`ValidatorState::above_max_seen_at`), else the stored end (`ValidatorState::hold_until`,
/// `rebate_cooldown_s` after the first `Compound` that saw it back under). None at weight 0 (a
/// validator being removed pauses nothing).
pub fn hold_end(s: &ValidatorState) -> Option<Timestamp> {
    if s.weight_bps == 0 {
        return None;
    }

    s.above_max_seen_at.map(|_| HOLD_OPEN).or(s.hold_until)
}

/// A weighted record that has served half the delay out pauses rebates. Last seen out, the time
/// since counts too (up to the cap, as the next sighting would count it): the hold after a rebate
/// is then a full half delay.
pub fn half_served(s: &ValidatorState, now: Timestamp, c: Clock) -> bool {
    let pending = match (s.out_since, s.last_seen_at) {
        (Some(_), Some(last)) => secs(last, now).min(c.unsighted_cap_s),
        _ => 0,
    };

    s.weight_bps > 0 && s.jailed_since.is_some() && 2 * (s.out_served_s + pending) >= delay_of(s, c)
}
