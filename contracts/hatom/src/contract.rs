use cosmwasm_std::{
    entry_point, Addr, BankMsg, Binary, Deps, DepsMut, Env, MessageInfo, Order, Reply, Response,
    StakingMsg, StdResult, Timestamp, Uint128,
};
use cw_utils::must_pay;

use crate::accrual::Lock;
use crate::chain;
use crate::error::ContractError;
use crate::math::{allocate_addition, Slot, BPS};
use crate::msg::{
    check_fee, BasketEntry, ExecuteMsg, InstantiateMsg, MigrateMsg, Params, QueryMsg,
    MIN_INITIAL_DEPOSIT,
};
use crate::ops::{self, recipient_or_sender};
use crate::proto;
use crate::state::{Accounting, Config, ValidatorState, ACCOUNTING, BASKET, CONFIG, OP_GUARD};
use crate::{compound, jail};

const CONTRACT_NAME: &str = "crates.io:hatom";
const CONTRACT_VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// instantiate / migrate

/// Creates the LST's denom, sets the basket, and delegates `initial_deposit` over it, minted 1:1
/// to the contract itself (dead shares: the supply never goes below them, so no first depositor
/// sets the rate). The funds pay the denom creation fee too.
#[entry_point]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, ContractError> {
    cw2::set_contract_version(deps.storage, CONTRACT_NAME, CONTRACT_VERSION)?;

    msg.params.validate()?;

    check_fee(msg.fee_bps)?;

    let deposit = msg.initial_deposit;
    let bond_denom = deps.querier.query_bonded_denom()?;

    if deposit < Uint128::new(MIN_INITIAL_DEPOSIT) || must_pay(&info, &bond_denom)? < deposit {
        return Err(ContractError::AmountTooSmall {});
    }

    let me = env.contract.address.to_string();
    let denom = format!("factory/{me}/{}", msg.subdenom);
    let cfg = Config {
        denom: denom.clone(),
        admin: deps.api.addr_validate(&msg.admin)?,
        pending_admin: None,
        fee_bps: msg.fee_bps,
        fee_recipient: deps.api.addr_validate(&msg.fee_recipient)?,
        operators: validate_all(deps.as_ref(), &msg.operators)?,
        paused: false,
        params: msg.params,
    };

    CONFIG.save(deps.storage, &cfg)?;
    ACCOUNTING.save(
        deps.storage,
        &Accounting {
            minted: deposit,
            burned: Uint128::zero(),
            imbalance_budget: Uint128::zero(),
            last_idle_after_fees: Uint128::zero(),
            last_compound: env.block.time,
            rebates_paused_until: Timestamp::from_seconds(0),
            lock: Lock::default(),
        },
    )?;
    set_basket(
        deps.storage,
        &deps.querier,
        &env.contract.address,
        &cfg.params,
        msg.basket.clone(),
    )?;

    // The deposit, water-filled over the basket by weight (every entry was found bonded).
    let slots: Vec<Slot> = msg
        .basket
        .iter()
        .map(|b| Slot {
            weight_bps: b.weight_bps,
            amount: Uint128::zero(),
        })
        .collect();
    let alloc = allocate_addition(&slots, &vec![true; slots.len()], deposit)?;
    let mut delegations = vec![];
    for (b, a) in msg.basket.iter().zip(alloc) {
        if a.is_zero() {
            continue;
        }
        BASKET.update(deps.storage, &b.validator, |s| -> StdResult<_> {
            let mut s = s.unwrap_or_default();
            s.expected += a;
            Ok(s)
        })?;
        delegations.push(StakingMsg::Delegate {
            validator: b.validator.clone(),
            amount: cosmwasm_std::Coin::new(a, &bond_denom),
        });
    }

    let display = msg.subdenom.clone();
    let metadata = proto::Metadata {
        description: msg.description,
        denom_units: vec![
            proto::DenomUnit {
                denom: denom.clone(),
                exponent: 0,
                aliases: vec![],
            },
            proto::DenomUnit {
                denom: display.clone(),
                exponent: chain::BOND_DENOM_DECIMALS,
                aliases: vec![],
            },
        ],
        base: denom.clone(),
        display,
        name: msg.name,
        symbol: msg.symbol,
        uri: String::new(),
        uri_hash: String::new(),
    };

    Ok(Response::new()
        .add_attribute("action", "instantiate")
        .add_attribute("denom", &denom)
        .add_attribute("dead_shares", deposit)
        .add_message(chain::create_denom(&me, &msg.subdenom))
        .add_message(chain::set_denom_metadata(&me, metadata))
        .add_messages(delegations)
        .add_message(chain::mint(&me, &denom, deposit, &me)))
}

/// The wasm admin's. Never backwards, never another contract (cw2). Books the LST burned outside
/// the contract since the last operation (`ops::book_outside_burn`), so the `State` query is right
/// at once; refused when the supply is above `minted − burned`.
#[entry_point]
pub fn migrate(mut deps: DepsMut, _env: Env, _msg: MigrateMsg) -> Result<Response, ContractError> {
    // A plain "major.minor.patch" compare.
    let stored = cw2::get_contract_version(deps.storage)?;
    let v = |s: &str| {
        s.split('.')
            .map(|x| x.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };

    if stored.contract != CONTRACT_NAME || v(&stored.version) > v(CONTRACT_VERSION) {
        return Err(cosmwasm_std::StdError::generic_err(format!(
            "cannot migrate from {} {}",
            stored.contract, stored.version
        ))
        .into());
    }

    cw2::set_contract_version(deps.storage, CONTRACT_NAME, CONTRACT_VERSION)?;
    let cfg = CONFIG.load(deps.storage)?;
    let booked = ops::book_outside_burn(&mut deps, &cfg.denom)?;

    Ok(Response::new()
        .add_attribute("action", "migrate")
        .add_attributes(booked))
}

// ---------------------------------------------------------------------------
// execute

/// The entry point of the messages. Funds are refused on every message but the three that take them;
/// nothing starts while another operation is open (`OP_GUARD`) but its `AssertInvariants`; the five
/// operations are refused while paused; the rest is the dispatch of SPEC §3.
#[entry_point]
pub fn execute(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, ContractError> {
    // Only these take funds; anything sent with other messages would be stranded (or, for the
    // bond denom, silently counted as rewards).
    if !matches!(
        msg,
        ExecuteMsg::MintFromNative { .. }
            | ExecuteMsg::MintFromLsm { .. }
            | ExecuteMsg::Burn { .. }
    ) {
        cw_utils::nonpayable(&info)?;
    }

    // Defence in depth: no operation starts between another's execute and its AssertInvariants.
    if OP_GUARD.exists(deps.storage) && !matches!(msg, ExecuteMsg::AssertInvariants { .. }) {
        return Err(ContractError::OpInProgress {});
    }

    let mut cfg = CONFIG.load(deps.storage)?;

    // The pause: every operation that moves stake, the weights or the rate.
    let operation = matches!(
        msg,
        ExecuteMsg::MintFromNative { .. }
            | ExecuteMsg::MintFromLsm { .. }
            | ExecuteMsg::Burn { .. }
            | ExecuteMsg::Compound {}
            | ExecuteMsg::ReportJailed { .. }
    );
    if operation && cfg.paused {
        return Err(ContractError::Paused {});
    }

    let admin = info.sender == cfg.admin;
    let admin_only = matches!(
        msg,
        ExecuteMsg::SetBasket { .. }
            | ExecuteMsg::SetFee { .. }
            | ExecuteMsg::SetOperators { .. }
            | ExecuteMsg::TransferAdmin { .. }
            | ExecuteMsg::Unpause {}
    );
    if admin_only && !admin {
        return Err(ContractError::Unauthorized {});
    }

    match msg {
        ExecuteMsg::MintFromNative {
            validator,
            recipient,
            max_legs,
            min_out,
        } => ops::mint_from_native(deps, env, info, validator, recipient, max_legs, min_out),
        ExecuteMsg::MintFromLsm { recipient, min_out } => {
            ops::mint_from_lsm(deps, env, info, recipient, min_out)
        }
        ExecuteMsg::Burn {
            recipient,
            share_owner,
            max_legs,
            split,
            min_out,
        } => {
            let recipient = recipient_or_sender(deps.as_ref(), &info, recipient)?;
            let share_owner = match share_owner {
                Some(o) => deps.api.addr_validate(&o)?,
                None => recipient.clone(),
            };

            ops::burn(
                deps,
                env,
                info,
                recipient,
                share_owner,
                max_legs,
                split,
                min_out,
            )
        }
        ExecuteMsg::Compound {} => compound::compound(deps, env),
        ExecuteMsg::AssertInvariants {
            value_before,
            supply_before,
            idle_before,
        } => compound::assert_invariants(deps, env, info, value_before, supply_before, idle_before),
        ExecuteMsg::ReportJailed { validator } => jail::report_jailed(deps, env, validator),
        ExecuteMsg::Sweep { denom } => {
            let bond = deps.querier.query_bonded_denom()?;
            if denom == bond || denom == cfg.denom {
                return Err(ContractError::Unauthorized {});
            }

            let coin = deps.querier.query_balance(&env.contract.address, &denom)?;
            if coin.amount.is_zero() {
                return Err(ContractError::AmountTooSmall {});
            }

            Ok(Response::new()
                .add_attribute("action", "sweep")
                .add_attribute("denom", &denom)
                .add_attribute("amount", coin.amount)
                .add_message(BankMsg::Send {
                    to_address: cfg.fee_recipient.to_string(),
                    amount: vec![coin],
                }))
        }
        ExecuteMsg::SetBasket { basket } => {
            // Rebates pause for the cooldown (never shortening one already running, e.g. after a
            // jail removal).
            let mut acc = ACCOUNTING.load(deps.storage)?;
            acc.rebates_paused_until = acc
                .rebates_paused_until
                .max(env.block.time.plus_seconds(cfg.params.rebate_cooldown_s));
            ACCOUNTING.save(deps.storage, &acc)?;
            set_basket(
                deps.storage,
                &deps.querier,
                &env.contract.address,
                &cfg.params,
                basket,
            )?;

            Ok(Response::new()
                .add_attribute("action", "set_basket")
                .add_attribute(
                    "rebates_paused_until",
                    acc.rebates_paused_until.seconds().to_string(),
                ))
        }
        ExecuteMsg::SetFee {
            fee_bps,
            fee_recipient,
        } => {
            check_fee(fee_bps)?;
            let recipient = deps.api.addr_validate(&fee_recipient)?;

            // The old fee on the idle rewards not through it yet first: the rate doesn't move.
            let res = compound::settle_fee(deps.branch(), &env, &cfg)?;

            cfg.fee_bps = fee_bps;
            cfg.fee_recipient = recipient;
            CONFIG.save(deps.storage, &cfg)?;

            Ok(res
                .add_attribute("action", "set_fee")
                .add_attribute("fee_bps", fee_bps.to_string())
                .add_attribute("fee_recipient", fee_recipient))
        }
        ExecuteMsg::SetOperators { operators } => {
            cfg.operators = validate_all(deps.as_ref(), &operators)?;
            CONFIG.save(deps.storage, &cfg)?;

            Ok(Response::new()
                .add_attribute("action", "set_operators")
                .add_attribute("operators", operators.join(",")))
        }
        ExecuteMsg::TransferAdmin { admin } => {
            let pending = deps.api.addr_validate(&admin)?;
            cfg.pending_admin = Some(pending);
            CONFIG.save(deps.storage, &cfg)?;

            Ok(Response::new()
                .add_attribute("action", "transfer_admin")
                .add_attribute("pending_admin", admin))
        }
        ExecuteMsg::AcceptAdmin {} => {
            if cfg.pending_admin.as_ref() != Some(&info.sender) {
                return Err(ContractError::Unauthorized {});
            }

            cfg.admin = info.sender;
            cfg.pending_admin = None;
            CONFIG.save(deps.storage, &cfg)?;

            Ok(Response::new()
                .add_attribute("action", "accept_admin")
                .add_attribute("admin", cfg.admin))
        }
        ExecuteMsg::Pause {} => {
            if !admin && !cfg.operators.contains(&info.sender) {
                return Err(ContractError::Unauthorized {});
            }

            cfg.paused = true;
            CONFIG.save(deps.storage, &cfg)?;

            Ok(Response::new()
                .add_attribute("action", "pause")
                .add_attribute("by", info.sender))
        }
        ExecuteMsg::Unpause {} => {
            cfg.paused = false;
            CONFIG.save(deps.storage, &cfg)?;

            Ok(Response::new().add_attribute("action", "unpause"))
        }
    }
}

/// Validates each address, dropping a repeat (the first stays).
fn validate_all(deps: Deps, addrs: &[String]) -> StdResult<Vec<Addr>> {
    let mut out: Vec<Addr> = vec![];
    for a in addrs {
        let a = deps.api.addr_validate(a)?;
        if !out.contains(&a) {
            out.push(a);
        }
    }

    Ok(out)
}

/// Validate and store a basket: 1 to `max_basket_size` validators, each bonded and at or under
/// the commission maximum, the weights (none 0) summing to 10 000.
pub fn set_basket(
    storage: &mut dyn cosmwasm_std::Storage,
    querier: &cosmwasm_std::QuerierWrapper,
    me: &Addr,
    params: &Params,
    basket: Vec<BasketEntry>,
) -> Result<(), ContractError> {
    // Every entry must be bonded (below), so a basket is never larger than the chain's active
    // set; the params may cap it lower.
    let cap = params.max_basket_size.unwrap_or(u32::MAX);
    if basket.is_empty() || basket.len() as u32 > cap {
        return Err(ContractError::InvalidBasket(format!(
            "size must be 1..={cap}"
        )));
    }

    if basket.iter().map(|b| b.weight_bps).sum::<u32>() != BPS {
        return Err(ContractError::InvalidBasket(
            "weights must sum to 10000".into(),
        ));
    }

    // No uppercase letter: the chain's bech32 decoder takes an address all in lowercase or all in
    // uppercase and nothing else, and keeps a validator under the spelling it was created with,
    // while delegations and share denoms come back in lowercase.
    let mut seen = std::collections::BTreeSet::new();
    for b in &basket {
        if b.weight_bps == 0
            || !seen.insert(b.validator.clone())
            || b.validator.bytes().any(|c| c.is_ascii_uppercase())
        {
            return Err(ContractError::InvalidBasket(format!(
                "bad entry {}",
                b.validator
            )));
        }
    }

    let names: Vec<String> = basket.iter().map(|b| b.validator.clone()).collect();
    for (b, commission) in basket
        .iter()
        .zip(crate::active_set::active_set(querier, &names)?)
    {
        if commission.ok_or_else(|| ContractError::NotBonded(b.validator.clone()))?
            > params.max_validator_commission
        {
            return Err(ContractError::CommissionTooHigh(b.validator.clone()));
        }
    }

    // Existing validators not in the new basket keep their delegation at weight 0 until drained:
    // the chain's delegation decides (the books are re-synced only at an operation's start, so a
    // validator holding rounding dust stays in the valuation). Jail reports are cleared: the new
    // basket's validators are all bonded (checked above), and the ones left out are being removed
    // anyway. A commission hold is cleared with the removal (the basket change's cooldown follows)
    // and stays for a validator that stays in the basket: its cooldown still starts from the first
    // Compound that sees it under the maximum.
    let existing: Vec<(String, ValidatorState)> = BASKET
        .range(storage, None, None, Order::Ascending)
        .collect::<StdResult<_>>()?;
    let held = if existing.iter().any(|(v, _)| !seen.contains(v)) {
        delegated_to(querier, me)?
    } else {
        Default::default()
    };
    for (v, mut s) in existing {
        if !seen.contains(&v) {
            if !held.contains(&v) {
                BASKET.remove(storage, &v);
            } else {
                s.weight_bps = 0;
                jail::clear_record(&mut s);
                s.above_max_seen_at = None;
                s.hold_until = None;
                BASKET.save(storage, &v, &s)?;
            }
        }
    }

    for b in basket {
        let mut s = BASKET.may_load(storage, &b.validator)?.unwrap_or_default();
        s.weight_bps = b.weight_bps;
        jail::clear_record(&mut s);
        BASKET.save(storage, &b.validator, &s)?;
    }

    Ok(())
}

/// The validators the contract holds a bond-denom delegation with, on the chain.
fn delegated_to(
    querier: &cosmwasm_std::QuerierWrapper,
    me: &Addr,
) -> StdResult<std::collections::HashSet<String>> {
    let bond_denom = querier.query_bonded_denom()?;
    Ok(querier
        .query_all_delegations(me)?
        .into_iter()
        .filter(|d| d.amount.denom == bond_denom && !d.amount.amount.is_zero())
        .map(|d| d.validator)
        .collect())
}

// ---------------------------------------------------------------------------
// reply / query

#[entry_point]
pub fn reply(deps: DepsMut, env: Env, msg: Reply) -> Result<Response, ContractError> {
    ops::reply(deps, env, msg)
}

#[entry_point]
pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> StdResult<Binary> {
    crate::query::query(deps, env, msg)
}
