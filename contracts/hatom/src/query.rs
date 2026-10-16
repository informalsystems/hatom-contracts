//! Queries, and the simulations: priced by the execution's own code over the same snapshot, so
//! they fail where the execution would and quote what it would do now.

use cosmwasm_std::{to_json_binary, Binary, Deps, Env, StdError, StdResult, Uint128};

use crate::active_set::mintable_mask;
use crate::error::ContractError;
use crate::jail;
use crate::msg::{
    Allocation, BasketEntry, BasketResponse, BasketValidator, BurnSimulation, JailRecord,
    MintSimulation, QueryMsg, RateResponse, StateResponse,
};
use crate::pricing::plan_mint;
use crate::quote::{
    default_mint, ensure_mintable, legs, limits, plan_exit, plan_split, stored_pause, weighted_out,
};
use crate::state::{Accounting, Config, ValidatorState, ACCOUNTING, BASKET, CONFIG};
use crate::valuation::{self, Snapshot, HOLD_OPEN};

struct QueryCtx {
    cfg: Config,
    acc: Accounting,
    snap: Snapshot,
}

/// The config, accounting and snapshot a query reads.
fn query_ctx(deps: Deps, env: &Env) -> StdResult<QueryCtx> {
    let cfg = CONFIG.load(deps.storage)?;
    let acc = ACCOUNTING.load(deps.storage)?;
    let snap = valuation::load(deps, env, &cfg, &acc, Uint128::zero())?;
    Ok(QueryCtx { cfg, acc, snap })
}

/// A contract error as the `StdError` a query returns: the inner one, else its message.
fn to_std(e: ContractError) -> StdError {
    match e {
        ContractError::Std(e) => e,
        e => StdError::generic_err(e.to_string()),
    }
}

/// Answers each `QueryMsg` from one `Snapshot`. The simulations are the execution's own pricing
/// (`quote`) and are refused while paused.
pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> StdResult<Binary> {
    match msg {
        QueryMsg::Config {} => to_json_binary(&CONFIG.load(deps.storage)?),
        QueryMsg::Basket {} => {
            let q = query_ctx(deps, &env)?;
            let p = &q.cfg.params;
            let (delay, probation) = (p.jail_removal_delay_s(), p.jail_probation_s());

            to_json_binary(&BasketResponse {
                validators: (0..q.snap.validators.len())
                    .map(|i| {
                        let s = BASKET.load(deps.storage, &q.snap.validators[i])?;
                        Ok(BasketValidator {
                            validator: q.snap.validators[i].clone(),
                            weight_bps: q.snap.slots[i].weight_bps,
                            delegated: q.snap.slots[i].amount,
                            expected: q.snap.expected[i],
                            jail: jail_record(&s, delay, probation),
                            above_max_seen_at: s.above_max_seen_at,
                            hold_until: s.hold_until,
                        })
                    })
                    .collect::<StdResult<_>>()?,
            })
        }
        QueryMsg::Rate {} => {
            let q = query_ctx(deps, &env)?;
            to_json_binary(&RateResponse {
                exchange_rate: q.snap.exchange_rate(),
                supply: q.snap.supply,
                holders_value: q.snap.holders_value(),
            })
        }
        QueryMsg::State {} => {
            let q = query_ctx(deps, &env)?;
            let s = &q.snap;
            let paused = stored_pause(&q.acc, env.block.time, s)
                || weighted_out(
                    s,
                    &mintable_mask(&deps.querier, s, q.cfg.params.max_validator_commission)?,
                );

            to_json_binary(&StateResponse {
                bond_denom: s.bond_denom.clone(),
                supply: s.supply,
                holders_value: s.holders_value(),
                exchange_rate: s.exchange_rate(),
                delegated: s.delegated(),
                idle: s.idle,
                unfeed: s.unfeed,
                imbalance_budget: s.budget,
                locked: s.locked,
                minted: q.acc.minted,
                burned: q.acc.burned,
                last_compound: q.acc.last_compound,
                rebates_paused_until: q.acc.rebates_paused_until,
                commission_hold_open: s.hold_until == Some(HOLD_OPEN),
                commission_hold_until: s
                    .hold_until
                    .filter(|&t| t != HOLD_OPEN && env.block.time < t),
                rebates_paused: paused,
                paused: q.cfg.paused,
            })
        }
        QueryMsg::SimulateMintNative {
            amount,
            validator,
            max_legs,
        } => {
            let q = query_ctx(deps, &env)?;
            to_json_binary(
                &simulate_mint_native(deps, &q, &env, amount, validator, max_legs)
                    .map_err(to_std)?,
            )
        }
        QueryMsg::SimulateDeposit { shares } => {
            let q = query_ctx(deps, &env)?;
            let mintable = mintable_mask(
                &deps.querier,
                &q.snap,
                q.cfg.params.max_validator_commission,
            )?;

            to_json_binary(&simulate_deposit(&q, &env, &mintable, &shares).map_err(to_std)?)
        }
        QueryMsg::SimulateBurn {
            amount,
            max_legs,
            split,
        } => {
            let q = query_ctx(deps, &env)?;
            to_json_binary(&simulate_burn(deps, &q, &env, amount, max_legs, split).map_err(to_std)?)
        }
    }
}

/// A validator's jail record as `Basket` shows it. Apart from the basket's loop, so the loop's
/// function stays well under the locals margin.
#[inline(never)]
fn jail_record(s: &ValidatorState, delay: u64, probation: u64) -> Option<JailRecord> {
    s.jailed_since.map(|jailed_since| JailRecord {
        jailed_since,
        last_seen_at: s.last_seen_at,
        out_served_s: jail::out_served(s),
        bonded_served_s: jail::bonded_served(s),
        seen_bonded_at: s.seen_bonded_at,
        delay_s: s.delay_s.max(delay),
        removable_at: jail::removable_at(s, s.delay_s.max(delay)),
        clears_at: jail::clears_at(s, probation),
    })
}

/// The non-zero `amounts` as an allocation by validator (`amounts` in the snapshot's order).
fn allocation(snap: &Snapshot, amounts: &[Uint128]) -> Vec<Allocation> {
    snap.validators
        .iter()
        .zip(amounts)
        .filter(|(_, a)| !a.is_zero())
        .map(|(v, a)| Allocation {
            validator: v.clone(),
            amount: *a,
        })
        .collect()
}

/// Refuses a simulation while paused, as the operation it simulates is.
fn ensure_unpaused(q: &QueryCtx) -> Result<(), ContractError> {
    if q.cfg.paused {
        return Err(ContractError::Paused {});
    }
    Ok(())
}

/// A deposit of `amount`, added as `add` per validator, priced as the execution prices it
/// (`plan_mint`, with the rebate pause as it stands).
fn simulate_mint(
    q: &QueryCtx,
    env: &Env,
    mintable: &[bool],
    add: Vec<Uint128>,
    amount: Uint128,
) -> Result<MintSimulation, ContractError> {
    ensure_unpaused(q)?;

    let s = &q.snap;
    let plan = plan_mint(
        &s.slots,
        &add,
        amount,
        s.holders_value(),
        s.supply,
        s.budget,
        &limits(&q.cfg.params, &q.acc, env.block.time, s, mintable),
    )?;

    Ok(MintSimulation {
        minted: plan.user,
        imbalance_fee: plan.penalty,
        imbalance_rebate: plan.rebate,
        allocation: allocation(s, &add),
    })
}

/// A deposit of LSM shares, priced as `MintFromLsm` executes it: once, for all of them.
fn simulate_deposit(
    q: &QueryCtx,
    env: &Env,
    mintable: &[bool],
    shares: &[Allocation],
) -> Result<MintSimulation, ContractError> {
    let mut add = vec![Uint128::zero(); q.snap.slots.len()];
    for s in shares {
        add[ensure_mintable(&q.snap, mintable, &s.validator)?] += s.amount;
    }

    let amount = add.iter().copied().sum();
    let mut sim = simulate_mint(q, env, mintable, add, amount)?;
    sim.allocation = shares.to_vec();

    Ok(sim)
}

/// `MintFromNative` priced as it executes: pinned to `validator` (which must be mintable), or
/// water-filled over the default fan-out (`default_mint`).
fn simulate_mint_native(
    deps: Deps,
    q: &QueryCtx,
    env: &Env,
    amount: Uint128,
    validator: Option<String>,
    max_legs: Option<u32>,
) -> Result<MintSimulation, ContractError> {
    let s = &q.snap;
    let p = &q.cfg.params;

    let mintable = mintable_mask(&deps.querier, s, p.max_validator_commission)?;
    let add = match validator {
        Some(v) => {
            let mut add = vec![Uint128::zero(); s.slots.len()];
            add[ensure_mintable(s, &mintable, &v)?] = amount;
            add
        }
        None => default_mint(s, &mintable, legs(p, max_legs), amount)?,
    };

    simulate_mint(q, env, &mintable, add, amount)
}

/// A burn, priced as `Burn` executes it: the caller's split, or the contract's own plan
/// (`plan_exit`) over the validators it holds stake with.
fn simulate_burn(
    deps: Deps,
    q: &QueryCtx,
    env: &Env,
    amount: Uint128,
    max_legs: Option<u32>,
    split: Option<Vec<BasketEntry>>,
) -> Result<BurnSimulation, ContractError> {
    ensure_unpaused(q)?;

    let s = &q.snap;
    let p = &q.cfg.params;

    let plan = match &split {
        Some(split) => plan_split(&deps.querier, p, &q.acc, env.block.time, s, split, amount)?,
        None => {
            let held: Vec<bool> = s.slots.iter().map(|x| !x.amount.is_zero()).collect();
            plan_exit(
                &deps.querier,
                p,
                &q.acc,
                env.block.time,
                s,
                &held,
                legs(p, max_legs),
                amount,
            )?
            .0
        }
    };

    Ok(BurnSimulation {
        value: plan.value,
        imbalance_fee: plan.penalty,
        imbalance_rebate: plan.rebate,
        out: plan.net,
        allocation: allocation(s, &plan.removal),
    })
}
