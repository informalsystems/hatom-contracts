//! Point-in-time valuation of the contract: one `AllDelegations`, the bond-denom balance, the
//! supply and storage. No rewards query: pending rewards count from the Compound that claims them
//! (`accrual`).

use cosmwasm_std::{Decimal256, Deps, Env, Order, StdResult, Timestamp, Uint128, Uint256};

use crate::accrual::Valuation;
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
    /// The imbalance budget as it counts now: capped at `budget_cap_bps` of the delegations
    /// (anything above is already the holders').
    pub budget: Uint128,
    /// The fee rate on rewards not yet through the fee.
    pub fee_rate: Decimal256,
    /// `Lk(now)`.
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

/// The budget as it counts at `now` (see `Snapshot::budget`).
pub fn effective_budget(acc: &Accounting, delegated: Uint128, budget_cap_bps: u32) -> Uint128 {
    acc.imbalance_budget
        .min(delegated.multiply_ratio(budget_cap_bps, BPS))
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
    let (mut validators, mut slots, mut expected) = (vec![], vec![], vec![]);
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
    }

    let idle = deps
        .querier
        .query_balance(me, &bond_denom)?
        .amount
        .saturating_sub(exclude_idle);

    let unfeed = idle.saturating_sub(acc.last_idle_after_fees);
    let supply = deps.querier.query_supply(&cfg.denom)?.amount;
    let delegated: Uint128 = slots.iter().map(|s| s.amount).sum();
    let budget = effective_budget(acc, delegated, cfg.params.imbalance.budget_cap_bps);

    Ok(Snapshot {
        bond_denom,
        validators,
        slots,
        expected,
        idle,
        unfeed,
        supply,
        budget,
        fee_rate: Decimal256::from_ratio(cfg.fee_bps, BPS),
        locked: acc.lock.remaining(now),
        record_pause,
        hold_until,
    })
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
