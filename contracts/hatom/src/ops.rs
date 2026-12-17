//! Mints and burns: priced on one snapshot, fan-out capped at `default_legs` (a caller's
//! `max_legs` up to `Params::max_legs`), and closed by `AssertInvariants`, which re-checks the
//! supply, the delegations and the rate, and books the rewards the delegation changes auto-claimed.

use cosmwasm_schema::cw_serde;
use cosmwasm_std::{
    from_json, to_json_binary, Addr, Attribute, BankMsg, Coin, CosmosMsg, Deps, DepsMut, Env,
    MessageInfo, Reply, Response, StakingMsg, StdError, StdResult, SubMsg, Uint128, Uint256,
    WasmMsg,
};
use cw_utils::must_pay;

use crate::active_set::mintable_mask;
use crate::chain::{self, decode_msg_response, parse_lsm_denom, response_coin};
use crate::error::ContractError;
use crate::msg::{BasketEntry, BurnResult, ExecuteMsg, MintResult};
use crate::pricing::plan_mint;
use crate::proto;
use crate::quote::{default_mint, ensure_mintable, legs, limits, plan_exit, plan_split};
use crate::state::{
    Config, PendingMint, PendingRedeemed, ACCOUNTING, BASKET, BURN_OUT, CONFIG, OP_GUARD,
    PENDING_MINT, PENDING_REDEEMED, REDEEMS,
};
use crate::valuation::{self, Snapshot};

pub const REPLY_REDEEM: u64 = 1;
pub const REPLY_TOKENIZE: u64 = 2;

#[cw_serde]
struct RedeemPayload {
    index: u32,
    validator: String,
}

#[cw_serde]
struct TokenizePayload {
    recipient: String,
}

/// Start an operation: none may be in progress. The books then take in any LST burned outside
/// the contract (`book_outside_burn`), before the operation reads them; returns its attribute, if
/// any, for the operation's response.
pub fn begin_op(deps: &mut DepsMut, cfg: &Config) -> Result<Vec<Attribute>, ContractError> {
    if OP_GUARD.exists(deps.storage) {
        return Err(ContractError::OpInProgress {});
    }

    OP_GUARD.save(deps.storage, &())?;
    book_outside_burn(deps, &cfg.denom)
}

/// Books as burned the LST supply missing from `minted − burned`: units burned outside the
/// contract. The supply check of `AssertInvariants` then holds again, and their value stays with
/// the other holders (the rate divides by the supply). A supply above `minted − burned` is refused: only the contract mints
/// its denom. Returns `outside_burned` with the amount booked, or nothing when the books match.
pub fn book_outside_burn(deps: &mut DepsMut, denom: &str) -> Result<Vec<Attribute>, ContractError> {
    let supply = deps.querier.query_supply(denom)?.amount;
    let mut acc = ACCOUNTING.load(deps.storage)?;
    let expected = acc.minted.checked_sub(acc.burned)?;

    if supply > expected {
        return Err(ContractError::Invariant(format!(
            "supply {supply} above minted - burned {expected}"
        )));
    }

    let gap = expected - supply;
    if gap.is_zero() {
        return Ok(vec![]);
    }

    acc.burned += gap;
    ACCOUNTING.save(deps.storage, &acc)?;
    Ok(vec![Attribute::new("outside_burned", gap.to_string())])
}

pub fn recipient_or_sender(
    deps: Deps,
    info: &MessageInfo,
    recipient: Option<String>,
) -> StdResult<Addr> {
    match recipient {
        Some(r) => deps.api.addr_validate(&r),
        None => Ok(info.sender.clone()),
    }
}

/// The contract's own `AssertInvariants` message with the readings it compares against (the
/// holders' value and supply before the operation, and the idle when the operation can claim
/// rewards).
pub fn assert_msg(
    env: &Env,
    value_before: Uint256,
    supply_before: Uint128,
    idle_before: Option<Uint128>,
) -> StdResult<CosmosMsg> {
    Ok(WasmMsg::Execute {
        contract_addr: env.contract.address.to_string(),
        msg: to_json_binary(&ExecuteMsg::AssertInvariants {
            value_before,
            supply_before,
            idle_before,
        })?,
        funds: vec![],
    }
    .into())
}

/// The imbalance budget after an operation: plus its penalty, minus its rebate (an error when the
/// rebate exceeds the two).
pub fn apply_budget(budget: Uint128, penalty: Uint128, rebate: Uint128) -> StdResult<Uint128> {
    Ok(budget.checked_add(penalty)?.checked_sub(rebate)?)
}

/// A mint of `amount` bond denom (already in the balance, excluded from `snap.idle`): delegate it
/// and mint to `recipient`. Pinned to `validator`, or spread over the `k` most under-weight
/// bonded validators at or under the commission maximum (`default_mint`). Returns the response (with its `AssertInvariants`) and the LST minted to
/// the recipient.
#[allow(clippy::too_many_arguments)]
pub fn mint_native(
    deps: &mut DepsMut,
    env: &Env,
    cfg: &Config,
    snap: &Snapshot,
    amount: Uint128,
    recipient: &Addr,
    validator: Option<&str>,
    k: usize,
) -> Result<(Response, Uint128), ContractError> {
    let params = &cfg.params;
    let mut acc = ACCOUNTING.load(deps.storage)?;
    acc.imbalance_budget = snap.budget;
    acc.lock = snap.lock;

    // New stake goes to the mintable validators, and rebates are off while a weighted one is not.
    let mintable = mintable_mask(&deps.querier, snap, params.max_validator_commission)?;
    let slots = &snap.slots;

    let add = match validator {
        Some(v) => {
            let i = ensure_mintable(snap, &mintable, v)?;
            let mut add = vec![Uint128::zero(); slots.len()];
            add[i] = amount;
            add
        }
        None => default_mint(snap, &mintable, k, amount)?,
    };

    let holders_value = snap.holders_value();
    let lim = limits(params, &acc, env.block.time, snap, &mintable);

    let plan = plan_mint(
        slots,
        &add,
        amount,
        holders_value,
        snap.supply,
        acc.imbalance_budget,
        &lim,
    )?;

    let (penalty, rebate, user) = (plan.penalty, plan.rebate, plan.user);

    acc.minted += user;
    acc.imbalance_budget = apply_budget(acc.imbalance_budget, penalty, rebate)?;
    ACCOUNTING.save(deps.storage, &acc)?;
    let mut res = Response::new()
        .set_data(to_json_binary(&MintResult { minted: user })?)
        .add_attribute("amount", amount)
        .add_attribute("imbalance_fee", penalty)
        .add_attribute("imbalance_rebate", rebate)
        .add_attribute("minted", user)
        .add_attribute("recipient", recipient);
    for (i, a) in add.iter().enumerate() {
        if a.is_zero() {
            continue;
        }

        let v = &snap.validators[i];
        BASKET.update(deps.storage, v, |s| -> StdResult<_> {
            let mut s = s.ok_or_else(|| StdError::generic_err("missing validator"))?;
            s.expected += *a;
            Ok(s)
        })?;

        res = res
            .add_attribute("validator", v)
            .add_message(StakingMsg::Delegate {
                validator: v.clone(),
                amount: Coin::new(*a, &snap.bond_denom),
            });
    }

    let res = res
        .add_message(chain::mint(
            env.contract.address.as_str(),
            &cfg.denom,
            user,
            recipient.as_str(),
        ))
        .add_message(assert_msg(
            env,
            holders_value,
            snap.supply,
            Some(snap.idle),
        )?);
    Ok((res, user))
}

/// `MintFromNative` (SPEC §3): takes the bond denom sent and mints through `mint_native`, refused
/// under the caller's `min_out`.
pub fn mint_from_native(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    validator: Option<String>,
    recipient: Option<String>,
    max_legs: Option<u32>,
    min_out: Option<Uint128>,
) -> Result<Response, ContractError> {
    let bond_denom = deps.querier.query_bonded_denom()?;
    let amount = must_pay(&info, &bond_denom)?;

    let cfg = CONFIG.load(deps.storage)?;
    let booked = begin_op(&mut deps, &cfg)?;
    let acc = ACCOUNTING.load(deps.storage)?;
    let recipient = recipient_or_sender(deps.as_ref(), &info, recipient)?;
    let (snap, synced) = valuation::load_op(&mut deps, &env, &cfg, &acc, amount)?;

    let k = legs(&cfg.params, max_legs);
    let (res, minted) = mint_native(
        &mut deps,
        &env,
        &cfg,
        &snap,
        amount,
        &recipient,
        validator.as_deref(),
        k,
    )?;

    ensure_min_out(minted, min_out)?;
    Ok(res
        .add_attribute("action", "mint_from_native")
        .add_attributes(booked)
        .add_attributes(synced))
}

/// The caller's guard on what an operation pays out (`min_out`): refused under it, before or
/// after its writes (a refusal reverts them all).
fn ensure_min_out(got: Uint128, min_out: Option<Uint128>) -> Result<(), ContractError> {
    match min_out {
        Some(min) if got < min => Err(ContractError::BelowMinimum { got, min }),
        _ => Ok(()),
    }
}

/// `MintFromLsm` (SPEC §3): redeems each LSM share sent (each a mintable validator's: bonded, at or
/// under the commission maximum) in a submessage. The reply of the last one (`on_redeemed`) prices
/// the whole deposit once and mints.
pub fn mint_from_lsm(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    recipient: Option<String>,
    min_out: Option<Uint128>,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let booked = begin_op(&mut deps, &cfg)?;
    let mut acc = ACCOUNTING.load(deps.storage)?;

    if info.funds.is_empty() {
        return Err(cw_utils::PaymentError::NoFunds {}.into());
    }

    let recipient = recipient_or_sender(deps.as_ref(), &info, recipient)?;
    let (snap, synced) = valuation::load_op(&mut deps, &env, &cfg, &acc, Uint128::zero())?;
    // The budget above its cap moves to the lock (`valuation::cap_budget`); the replies price
    // from `acc`.
    acc.imbalance_budget = snap.budget;
    acc.lock = snap.lock;
    ACCOUNTING.save(deps.storage, &acc)?;

    let me = env.contract.address.to_string();
    let mintable = mintable_mask(&deps.querier, &snap, cfg.params.max_validator_commission)?;

    let mut submsgs = vec![];
    for coin in &info.funds {
        let (valoper, _) = parse_lsm_denom(&coin.denom)?;
        let index = ensure_mintable(&snap, &mintable, valoper)?;

        submsgs.push(
            SubMsg::reply_on_success(chain::redeem_tokens(&me, coin), REPLY_REDEEM).with_payload(
                to_json_binary(&RedeemPayload {
                    index: index as u32,
                    validator: snap.validators[index].clone(),
                })?,
            ),
        );
    }

    let holders_value = snap.holders_value();
    PENDING_MINT.save(
        deps.storage,
        &PendingMint {
            recipient: recipient.clone(),
            holders_value,
            supply: snap.supply,
            slots: snap.slots.clone(),
            limits: limits(&cfg.params, &acc, env.block.time, &snap, &mintable),
            min_out,
        },
    )?;

    PENDING_REDEEMED.save(
        deps.storage,
        &PendingRedeemed {
            remaining: submsgs.len() as u32,
            received: vec![],
        },
    )?;

    Ok(Response::new()
        .add_attribute("action", "mint_from_lsm")
        .add_attributes(booked)
        .add_attributes(synced)
        .add_attribute("recipient", &recipient)
        .add_submessages(submsgs)
        .add_message(assert_msg(
            &env,
            holders_value,
            snap.supply,
            Some(snap.idle),
        )?))
}

/// `recipient` is paid the shares; `share_owner` owns their tokenize-share records (the staking
/// rewards the shares earn until and at their redeem are the owner's).
#[allow(clippy::too_many_arguments)]
pub fn burn(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    recipient: Addr,
    share_owner: Addr,
    max_legs: Option<u32>,
    split: Option<Vec<BasketEntry>>,
    min_out: Option<Uint128>,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let booked = begin_op(&mut deps, &cfg)?;

    let mut acc = ACCOUNTING.load(deps.storage)?;
    let lsd_amount = must_pay(&info, &cfg.denom)?;
    let (snap, synced) = valuation::load_op(&mut deps, &env, &cfg, &acc, Uint128::zero())?;
    acc.imbalance_budget = snap.budget;
    acc.lock = snap.lock;

    let holders_value = snap.holders_value();
    let (plan, widened) = match &split {
        // The caller's shares of the fair payout, never refused for its penalty.
        Some(split) => (
            plan_split(
                &deps.querier,
                &cfg.params,
                &acc,
                env.block.time,
                &snap,
                split,
                lsd_amount,
            )?,
            None,
        ),
        // The contract's own plan: the `k` most over-weight validators it holds stake with, more
        // only to cover the amount or when the penalty would refuse the exit (`plan_exit`). The
        // active set is asked only if the burn would pay a rebate.
        None => {
            let held: Vec<bool> = snap.slots.iter().map(|s| !s.amount.is_zero()).collect();
            plan_exit(
                &deps.querier,
                &cfg.params,
                &acc,
                env.block.time,
                &snap,
                &held,
                legs(&cfg.params, max_legs),
                lsd_amount,
            )?
        }
    };

    ensure_min_out(plan.net, min_out)?;
    let (value, penalty, rebate, net, removal) = (
        plan.value,
        plan.penalty,
        plan.rebate,
        plan.net,
        plan.removal,
    );

    acc.burned += lsd_amount;
    acc.imbalance_budget = apply_budget(acc.imbalance_budget, penalty, rebate)?;
    ACCOUNTING.save(deps.storage, &acc)?;
    BURN_OUT.save(deps.storage, &vec![])?;

    let me = env.contract.address.to_string();
    let payload = to_json_binary(&TokenizePayload {
        recipient: recipient.to_string(),
    })?;
    let mut submsgs = vec![];
    for (i, amount) in removal.iter().enumerate() {
        if amount.is_zero() {
            continue;
        }

        let v = &snap.validators[i];
        BASKET.update(deps.storage, v, |s| -> StdResult<_> {
            let mut s = s.ok_or_else(|| StdError::generic_err("missing validator"))?;
            s.expected = s.expected.saturating_sub(*amount);
            Ok(s)
        })?;

        submsgs.push(
            SubMsg::reply_on_success(
                chain::tokenize_shares(
                    &me,
                    v,
                    Coin::new(*amount, &snap.bond_denom),
                    share_owner.as_str(),
                ),
                REPLY_TOKENIZE,
            )
            .with_payload(payload.clone()),
        );
    }

    let mut res = Response::new();
    // The penalty over the asked legs would have refused the exit: it took from this many.
    if let Some(n) = widened {
        res = res.add_attribute("widened_to", n.to_string());
    }
    Ok(res
        .add_attribute("action", "burn")
        .add_attributes(booked)
        .add_attributes(synced)
        .add_attribute("burned", lsd_amount)
        .add_attribute("value", value)
        .add_attribute("imbalance_fee", penalty)
        .add_attribute("imbalance_rebate", rebate)
        .add_attribute("out", net)
        .add_message(chain::burn(&me, &cfg.denom, lsd_amount))
        .add_submessages(submsgs)
        .add_message(assert_msg(
            &env,
            holders_value,
            snap.supply,
            Some(snap.idle),
        )?))
}

/// The replies of the submessages: a redeem (`REPLY_REDEEM`, counted by `on_redeemed`) and a
/// tokenize (`REPLY_TOKENIZE`: its shares are sent to the burn's recipient and listed in the
/// response's data).
pub fn reply(deps: DepsMut, env: Env, msg: Reply) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let res = msg.result.into_result().map_err(StdError::generic_err)?;

    match msg.id {
        REPLY_REDEEM => {
            let r: proto::MsgRedeemTokensForSharesResponse =
                decode_msg_response(&res, &chain::redeem_response_type())?;
            let tokens = response_coin(r.amount)?.amount;

            let RedeemPayload { index, validator } = from_json(&msg.payload)?;
            on_redeemed(deps, env, &cfg, index as usize, validator, tokens)
        }
        REPLY_TOKENIZE => {
            let r: proto::MsgTokenizeSharesResponse =
                decode_msg_response(&res, &chain::tokenize_response_type())?;
            let shares = response_coin(r.amount)?;

            let TokenizePayload { recipient } = from_json(&msg.payload)?;
            let mut all = BURN_OUT.may_load(deps.storage)?.unwrap_or_default();
            all.push(shares.clone());
            BURN_OUT.save(deps.storage, &all)?;
            Ok(Response::new()
                .add_attribute("lsm_share", shares.to_string())
                .set_data(to_json_binary(&BurnResult { shares: all })?)
                .add_message(BankMsg::Send {
                    to_address: recipient,
                    amount: vec![shares],
                }))
        }
        id => Err(StdError::generic_err(format!("unknown reply id {id}")).into()),
    }
}

/// Books one redeemed share in its validator's expected delegation. The last share of a deposit
/// prices the whole deposit (`PendingMint`) and mints once.
fn on_redeemed(
    deps: DepsMut,
    env: Env,
    cfg: &Config,
    index: usize,
    validator: String,
    tokens: Uint128,
) -> Result<Response, ContractError> {
    BASKET.update(deps.storage, &validator, |s| -> StdResult<_> {
        let mut s = s.ok_or_else(|| StdError::generic_err("missing validator"))?;
        s.expected += tokens;
        Ok(s)
    })?;
    REDEEMS.update(deps.storage, &validator, |n| -> StdResult<_> {
        Ok(n.unwrap_or_default() + 1)
    })?;

    let mut pr = PENDING_REDEEMED.load(deps.storage)?;
    pr.received.push((index as u32, tokens));
    pr.remaining -= 1;

    let res = Response::new()
        .add_attribute("redeemed_validator", &validator)
        .add_attribute("redeemed_tokens", tokens);

    if pr.remaining > 0 {
        PENDING_REDEEMED.save(deps.storage, &pr)?;
        return Ok(res);
    }

    // The last share: price the whole deposit once, mint once.
    PENDING_REDEEMED.remove(deps.storage);
    let pm = PENDING_MINT.load(deps.storage)?;
    PENDING_MINT.remove(deps.storage);

    let mut acc = ACCOUNTING.load(deps.storage)?;
    let mut add = vec![Uint128::zero(); pm.slots.len()];
    for (i, t) in &pr.received {
        add[*i as usize] += *t;
    }

    let amount: Uint128 = add.iter().copied().sum();

    let plan = plan_mint(
        &pm.slots,
        &add,
        amount,
        pm.holders_value,
        pm.supply,
        acc.imbalance_budget,
        &pm.limits,
    )?;

    ensure_min_out(plan.user, pm.min_out)?;

    acc.minted += plan.user;
    acc.imbalance_budget = apply_budget(acc.imbalance_budget, plan.penalty, plan.rebate)?;
    ACCOUNTING.save(deps.storage, &acc)?;

    Ok(res
        .set_data(to_json_binary(&MintResult { minted: plan.user })?)
        .add_attribute("deposited", amount)
        .add_attribute("imbalance_fee", plan.penalty)
        .add_attribute("imbalance_rebate", plan.rebate)
        .add_attribute("minted", plan.user)
        .add_message(chain::mint(
            env.contract.address.as_str(),
            &cfg.denom,
            plan.user,
            pm.recipient.as_str(),
        )))
}
