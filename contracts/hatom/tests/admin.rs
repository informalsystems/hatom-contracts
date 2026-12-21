//! Instantiate, the admin (two-step transfer), the operators and the pause, the fee, the basket,
//! the sweep and the migration.

mod common;

use common::*;
use cosmwasm_std::{Coin, Decimal, Uint128};
use hatom::msg::{BasketEntry, ExecuteMsg, MigrateMsg, QueryMsg, MAX_FEE_BPS, MIN_INITIAL_DEPOSIT};
use hatom::state::{Config, ACCOUNTING};

fn config(c: &Chain) -> Config {
    c.q(QueryMsg::Config {})
}

/// Instantiate creates the denom (with its metadata, paying the creation fee), delegates the
/// deposit over the basket by weight and mints it 1:1 to the contract itself.
#[test]
fn instantiate_creates_the_denom_and_the_dead_shares() {
    let c = Chain::with(3, |m| {
        m.basket = basket(&[5_000, 3_000, 2_000]);
        m.initial_deposit = Uint128::new(10 * ATOM);
    });
    let st = c.st.borrow();
    assert_eq!(
        st.denoms.get(&c.denom),
        Some(&c.me.to_string()),
        "the contract is the denom's admin"
    );

    let md = &st.metadata[&c.denom];
    assert_eq!(
        (md.base.as_str(), md.display.as_str(), md.symbol.as_str()),
        (c.denom.as_str(), "hatom", "hATOM")
    );
    assert_eq!(md.denom_units[1].exponent, 6);
    assert_eq!(
        (st.bal(c.me.as_str(), &c.denom), st.supply[&c.denom]),
        (10 * ATOM, 10 * ATOM),
        "the dead shares, the contract's own"
    );
    assert_eq!(
        [0, 1, 2].map(|i| st.delegation(c.me.as_str(), &val(i))),
        [5 * ATOM, 3 * ATOM, 2 * ATOM]
    );
    assert_eq!(
        st.bal(c.me.as_str(), BOND),
        0,
        "the rest paid the creation fee"
    );

    drop(st);
    let cfg = config(&c);
    assert_eq!(
        (
            cfg.admin,
            cfg.fee_bps,
            cfg.fee_recipient,
            cfg.operators,
            cfg.paused
        ),
        (
            c.admin.clone(),
            1_000,
            c.fee_recipient.clone(),
            vec![c.operator.clone()],
            false
        )
    );

    let s = c.state();
    assert_eq!(
        (s.supply.u128(), s.minted.u128(), s.exchange_rate),
        (10 * ATOM, 10 * ATOM, cosmwasm_std::Decimal256::one())
    );
    c.check_invariants();
}

type Change = Box<dyn Fn(&mut hatom::msg::InstantiateMsg)>;

#[test]
fn instantiate_refuses_bad_settings() {
    let cases: Vec<(Change, &str)> = vec![
        (Box::new(|m| m.initial_deposit = Uint128::new(MIN_INITIAL_DEPOSIT - 1)), "amount too small"),
        (Box::new(|m| m.fee_bps = MAX_FEE_BPS + 1), "fee above the maximum (5000 bps)"),
        (Box::new(|m| m.params.imbalance.max_fee_bps = 2_001), "invalid params: imbalance.max_fee_bps above 2000"),
        (Box::new(|m| m.params.imbalance.max_rebate_bps = 501), "invalid params: imbalance.max_rebate_bps above 500"),
        (Box::new(|m| m.params.imbalance.budget_cap_bps = 1_001), "invalid params: imbalance.budget_cap_bps above 1000"),
        (Box::new(|m| m.params.imbalance.lambda = cosmwasm_std::Decimal256::percent(1_001)), "invalid params: lambda above 10"),
        (Box::new(|m| m.params.max_validator_commission = Decimal::percent(51)), "invalid params: max_validator_commission above 50%"),
        (Box::new(|m| m.params.max_basket_size = Some(0)), "invalid params: max_basket_size of 0"),
        (Box::new(|m| m.params.rebate_cooldown_s = 30 * 86_400 + 1), "invalid params: rebate_cooldown_s above 30 days"),
        (Box::new(|m| m.params.unbonding_time_s = 0), "invalid params: unbonding_time_s outside 1 s to 60 days"),
        (Box::new(|m| m.params.release_floor_s = 3_599), "invalid params: release_floor_s outside 1 hour to 1 day"),
        (Box::new(|m| m.params.release_floor_s = 86_401), "invalid params: release_floor_s outside 1 hour to 1 day"),
        (Box::new(|m| m.params.default_legs = 0), "invalid params: legs outside 1 <= default_legs <= max_legs <= 50"),
        (Box::new(|m| m.params.max_legs = 51), "invalid params: legs outside 1 <= default_legs <= max_legs <= 50"),
        (Box::new(|m| (m.params.default_legs, m.params.max_legs) = (5, 4)), "invalid params: legs outside 1 <= default_legs <= max_legs <= 50"),
        (Box::new(|m| m.basket = vec![]), "invalid basket: size must be 1..=4294967295"),
        (Box::new(|m| m.basket[0].weight_bps += 1), "invalid basket: weights must sum to 10000"),
        (Box::new(|m| m.admin = "nobody".into()), "Generic error: Invalid input: human address too short for this mock implementation (must be >= 3)."),
    ];

    for (f, want) in cases {
        let mut c = Chain::bare(2);
        let mut msg = c.instantiate_msg();

        f(&mut msg);
        let admin = c.admin.clone();
        let err = c
            .instantiate(&admin, &[Coin::new(CREATION_FEE + DEAD, BOND)], msg)
            .unwrap_err();
        assert!(
            err.contains(want) || want.starts_with("Generic error: Invalid input"),
            "{err} (wanted {want})"
        );
        assert!(c.st.borrow().denoms.is_empty());
    }
    // Funds short of the deposit, or of the creation fee on top of it.
    for funds in [
        vec![Coin::new(DEAD - 1, BOND)],
        vec![Coin::new(CREATION_FEE + DEAD - 1, BOND)],
        vec![],
    ] {
        let mut c = Chain::bare(2);
        let (admin, msg) = (c.admin.clone(), c.instantiate_msg());
        assert!(c.instantiate(&admin, &funds, msg).is_err(), "{funds:?}");
        assert!(c.st.borrow().denoms.is_empty());
    }
    // A validator out of the bonded set, or above the commission maximum.
    let mut c = Chain::bare(2);

    c.set_bonded(1, false);
    let (admin, msg) = (c.admin.clone(), c.instantiate_msg());
    assert_eq!(
        c.instantiate(&admin, &[Coin::new(CREATION_FEE + DEAD, BOND)], msg)
            .unwrap_err(),
        format!(
            "validator {} is not bonded, or above the commission maximum",
            val(1)
        )
    );

    let mut c = Chain::bare(2);

    c.set_commission(0, 2_001);
    let (admin, msg) = (c.admin.clone(), c.instantiate_msg());
    assert_eq!(
        c.instantiate(&admin, &[Coin::new(CREATION_FEE + DEAD, BOND)], msg)
            .unwrap_err(),
        format!("validator {} commission is above the maximum", val(0))
    );
}

/// The dead shares are the contract's for good: no first depositor sets the rate. A donation
/// before the first deposit raises the rate for the dead shares, not for the donor.
#[test]
fn the_first_depositor_cannot_inflate_the_rate() {
    let mut c = Chain::new(2, &[5_000, 5_000]);
    let (attacker, victim) = (c.addr("attacker"), c.addr("victim"));

    c.mint(&attacker, 2, None).unwrap();
    // A donation of 1,000 ATOM to the contract's balance.
    let me = c.me.clone();

    c.give(&me, BOND, 1_000 * ATOM);
    c.mint(&victim, 10 * ATOM, None).unwrap();
    // The victim's units are worth what it paid, less rounding of a unit's value.
    let s = c.state();
    let (hv, supply) = (
        Uint128::try_from(s.holders_value).unwrap().u128(),
        s.supply.u128(),
    );
    let worth = c.lst(&victim) * hv / supply;
    assert!(
        10 * ATOM - worth <= hv / supply + 1,
        "the victim lost {}",
        10 * ATOM - worth
    );

    // The attacker's 2 units own a 2 / 1,000,002 share of the donation, at most.
    let attacker_worth = c.lst(&attacker) * hv / supply;
    assert!(attacker_worth < 2_000 + 2, "{attacker_worth}");
    c.check_invariants();
}

#[test]
fn the_admin_moves_in_two_steps() {
    let mut c = Chain::new(2, &[5_000, 5_000]);
    let (next, other) = (c.addr("next"), c.addr("other"));
    let admin = c.admin.clone();
    assert_eq!(
        c.exec(
            &other,
            &[],
            ExecuteMsg::TransferAdmin {
                admin: other.to_string()
            }
        )
        .unwrap_err(),
        "unauthorized"
    );

    c.exec(
        &admin,
        &[],
        ExecuteMsg::TransferAdmin {
            admin: next.to_string(),
        },
    )
    .unwrap();

    assert_eq!(
        (config(&c).admin, config(&c).pending_admin),
        (admin.clone(), Some(next.clone()))
    );

    // The old admin keeps every right until the new one accepts.
    c.exec(&admin, &[], ExecuteMsg::SetOperators { operators: vec![] })
        .unwrap();

    assert_eq!(
        c.exec(&other, &[], ExecuteMsg::AcceptAdmin {}).unwrap_err(),
        "unauthorized"
    );

    // A new proposal replaces the pending one.
    c.exec(
        &admin,
        &[],
        ExecuteMsg::TransferAdmin {
            admin: other.to_string(),
        },
    )
    .unwrap();

    assert_eq!(
        c.exec(&next, &[], ExecuteMsg::AcceptAdmin {}).unwrap_err(),
        "unauthorized"
    );

    c.exec(
        &admin,
        &[],
        ExecuteMsg::TransferAdmin {
            admin: next.to_string(),
        },
    )
    .unwrap();
    c.exec(&next, &[], ExecuteMsg::AcceptAdmin {}).unwrap();

    assert_eq!(
        (config(&c).admin, config(&c).pending_admin),
        (next.clone(), None)
    );
    assert_eq!(
        c.exec(&admin, &[], ExecuteMsg::Unpause {}).unwrap_err(),
        "unauthorized"
    );
    assert_eq!(
        c.exec(&next, &[], ExecuteMsg::AcceptAdmin {}).unwrap_err(),
        "unauthorized",
        "accepted once"
    );

    c.exec(&next, &[], ExecuteMsg::Unpause {}).unwrap();
}

/// The admin's messages are the admin's alone; the operators may pause and nothing else.
#[test]
fn the_admin_messages_are_the_admins() {
    let mut c = Chain::new(2, &[5_000, 5_000]);
    let (op, other) = (c.operator.clone(), c.addr("other"));
    let msgs = [
        ExecuteMsg::SetBasket {
            basket: basket(&[5_000, 5_000]),
        },
        ExecuteMsg::SetFee {
            fee_bps: 0,
            fee_recipient: other.to_string(),
        },
        ExecuteMsg::SetOperators {
            operators: vec![other.to_string()],
        },
        ExecuteMsg::TransferAdmin {
            admin: other.to_string(),
        },
        ExecuteMsg::Unpause {},
    ];

    for m in msgs {
        for who in [&op, &other] {
            assert_eq!(
                c.exec(who, &[], m.clone()).unwrap_err(),
                "unauthorized",
                "{m:?}"
            );
        }
    }

    assert_eq!(
        c.exec(&other, &[], ExecuteMsg::Pause {}).unwrap_err(),
        "unauthorized"
    );

    // None takes funds.
    let admin = c.admin.clone();

    c.give(&admin, BOND, 1);

    assert!(c
        .exec(&admin, &[Coin::new(1u128, BOND)], ExecuteMsg::Pause {})
        .unwrap_err()
        .contains("accept funds"));
}

/// The pause: the admin or an operator; mints, burns, Compound and jail reports refused; the admin
/// alone resumes. The admin's settings, the sweep and the queries go on.
#[test]
fn the_pause_stops_every_operation_until_the_admin_resumes() {
    let mut c = Chain::new(3, &[5_000, 3_000, 2_000]);
    let alice = c.addr("alice");

    c.mint(&alice, 1_000 * ATOM, None).unwrap();
    let op = c.operator.clone();
    let res = c.exec(&op, &[], ExecuteMsg::Pause {}).unwrap();
    assert_eq!(attr(&res, "by"), op.to_string());
    assert!(config(&c).paused && c.state().paused);

    let share = format!("{}/1", val(0));

    c.give(&alice, &share, ATOM);
    let denom = c.denom.clone();
    let paused = "the contract is paused";
    assert_eq!(c.mint(&alice, ATOM, None).unwrap_err(), paused);
    assert_eq!(
        c.exec(
            &alice,
            &[Coin::new(ATOM, &share)],
            ExecuteMsg::MintFromLsm {
                recipient: None,
                min_out: None
            }
        )
        .unwrap_err(),
        paused
    );
    assert_eq!(
        c.exec(
            &alice,
            &[Coin::new(ATOM, &denom)],
            ExecuteMsg::Burn {
                recipient: None,
                share_owner: None,
                max_legs: None,
                split: None,
                min_out: None
            }
        )
        .unwrap_err(),
        paused
    );
    assert_eq!(c.compound().unwrap_err(), paused);
    assert_eq!(
        c.exec(&alice, &[], ExecuteMsg::ReportJailed { validator: val(0) })
            .unwrap_err(),
        paused
    );
    // An operator can't resume; the admin's settings go on meanwhile.
    assert_eq!(
        c.exec(&op, &[], ExecuteMsg::Unpause {}).unwrap_err(),
        "unauthorized"
    );

    c.admin(ExecuteMsg::SetFee {
        fee_bps: 500,
        fee_recipient: c.fee_recipient.to_string(),
    })
    .unwrap();
    c.admin(ExecuteMsg::SetBasket {
        basket: basket(&[4_000, 4_000, 2_000]),
    })
    .unwrap();
    c.admin(ExecuteMsg::Pause {}).unwrap();
    let _ = c.q::<hatom::msg::BasketResponse>(QueryMsg::Basket {});

    c.admin(ExecuteMsg::Unpause {}).unwrap();

    assert!(!config(&c).paused);

    c.mint(&alice, ATOM, None).unwrap();
    c.burn(&alice, ATOM / 2, None).unwrap();
    c.advance(100);
    c.compound().unwrap();
    // Removed operators can't pause.
    c.admin(ExecuteMsg::SetOperators { operators: vec![] })
        .unwrap();

    assert_eq!(
        c.exec(&op, &[], ExecuteMsg::Pause {}).unwrap_err(),
        "unauthorized"
    );
    c.check_invariants();
}

/// A fee change: bounded, at once, and rate-neutral: the idle rewards not yet through the fee are
/// charged the old fee first, to the old recipient; the new fee and recipient take the next
/// Compound's.
#[test]
fn a_fee_change_moves_no_rate_and_applies_from_then() {
    let mut c = Chain::new(3, &[5_000, 3_000, 2_000]);
    let alice = c.addr("alice");

    c.mint(&alice, 10_000 * ATOM, None).unwrap();
    c.advance(12_600);
    c.compound().unwrap();
    c.advance(100_000);
    // Auto-claimed rewards waiting for the fee (a pinned mint claims its validator's).
    c.mint(&alice, ATOM, Some(0)).unwrap();
    let unfeed = c.state().unfeed.u128();
    assert!(unfeed > 0);

    let (old, new) = (c.fee_recipient.clone(), c.addr("new_recipient"));
    assert_eq!(
        c.admin(ExecuteMsg::SetFee {
            fee_bps: MAX_FEE_BPS + 1,
            fee_recipient: new.to_string()
        })
        .unwrap_err(),
        "fee above the maximum (5000 bps)"
    );

    let (r0, before) = (c.rate(), c.lst(&old));
    let res = c
        .admin(ExecuteMsg::SetFee {
            fee_bps: 3_000,
            fee_recipient: new.to_string(),
        })
        .unwrap();
    assert_eq!(
        attr(&res, "fee"),
        (unfeed / 10).to_string(),
        "the old 10% on the idle rewards"
    );
    assert!(c.lst(&old) > before, "minted to the old recipient");
    assert!(c.rate() >= r0, "{r0} -> {}", c.rate());
    assert!(c.state().unfeed.is_zero());

    let cfg = config(&c);
    assert_eq!((cfg.fee_bps, cfg.fee_recipient), (3_000, new.clone()));

    // The next Compound: 30%, to the new recipient.
    c.advance(12_600);
    let res = c.compound().unwrap();
    let rewards: u128 = attr(&res, "rewards").parse().unwrap();
    assert_eq!(attr(&res, "fee"), (rewards * 3 / 10).to_string());
    assert!(c.lst(&new) > 0);

    // A fee of 0: nothing minted.
    c.admin(ExecuteMsg::SetFee {
        fee_bps: 0,
        fee_recipient: new.to_string(),
    })
    .unwrap();
    let held = c.lst(&new);

    c.advance(12_600);
    let res = c.compound().unwrap();
    assert_eq!((attr(&res, "fee"), c.lst(&new)), ("0".to_string(), held));
    c.check_invariants();
}

/// A basket change: validated, rebates off for the cooldown (never shortened), and validators
/// left out keep their stake at weight 0 until burns drain it.
#[test]
fn a_basket_change_pauses_rebates_for_the_cooldown() {
    let mut c = Chain::new(4, &[5_000, 3_000, 2_000]);
    let alice = c.addr("alice");

    c.mint(&alice, 10_000 * ATOM, None).unwrap();
    c.advance(100);
    c.admin(ExecuteMsg::SetBasket {
        basket: vec![
            BasketEntry {
                validator: val(0),
                weight_bps: 5_000,
            },
            BasketEntry {
                validator: val(3),
                weight_bps: 5_000,
            },
        ],
    })
    .unwrap();
    let s = c.state();
    assert!(s.rebates_paused);
    assert_eq!(s.rebates_paused_until.seconds(), T0 + 100 + 3_600);

    let b: hatom::msg::BasketResponse = c.q(QueryMsg::Basket {});
    let w: Vec<(String, u32, bool)> = b
        .validators
        .iter()
        .map(|v| (v.validator.clone(), v.weight_bps, v.delegated.is_zero()))
        .collect();
    assert_eq!(
        w,
        vec![
            (val(0), 5_000, false),
            (val(1), 0, false),
            (val(2), 0, false),
            (val(3), 5_000, true)
        ]
    );

    // A cooldown already running further out is kept.
    let mut acc = ACCOUNTING.load(&c.deps.storage).unwrap();

    acc.rebates_paused_until = cosmwasm_std::Timestamp::from_seconds(T0 + 100_000);
    ACCOUNTING.save(&mut c.deps.storage, &acc).unwrap();
    c.admin(ExecuteMsg::SetBasket {
        basket: basket(&[5_000, 3_000, 2_000]),
    })
    .unwrap();

    assert_eq!(c.state().rebates_paused_until.seconds(), T0 + 100_000);

    // The size cap.
    c.set_params(|p| p.max_basket_size = Some(2));

    assert_eq!(
        c.admin(ExecuteMsg::SetBasket {
            basket: basket(&[5_000, 3_000, 2_000])
        })
        .unwrap_err(),
        "invalid basket: size must be 1..=2"
    );
    c.check_invariants();
}

/// The sweep: anyone, any denom but the bond denom and the LST's, to the fee recipient.
#[test]
fn the_sweep_sends_stray_tokens_to_the_fee_recipient() {
    let mut c = Chain::new(2, &[5_000, 5_000]);
    let (me, anyone) = (c.me.clone(), c.addr("anyone"));
    let share = format!("{}/1", val(0));

    c.give(&me, &share, 7);
    c.exec(
        &anyone,
        &[],
        ExecuteMsg::Sweep {
            denom: share.clone(),
        },
    )
    .unwrap();

    assert_eq!(c.bal(&c.fee_recipient.clone(), &share), 7);
    assert_eq!(
        c.exec(&anyone, &[], ExecuteMsg::Sweep { denom: share })
            .unwrap_err(),
        "amount too small"
    );

    for d in [BOND.to_string(), c.denom.clone()] {
        assert_eq!(
            c.exec(&anyone, &[], ExecuteMsg::Sweep { denom: d })
                .unwrap_err(),
            "unauthorized"
        );
    }
}

/// The migration: the same contract at the same or a later version only.
#[test]
fn migrate_is_the_same_contract_forward_only() {
    let mut c = Chain::new(2, &[5_000, 5_000]);
    let env = c.env();

    hatom::contract::migrate(c.deps.as_mut(), env.clone(), MigrateMsg {}).unwrap();
    cw2::set_contract_version(&mut c.deps.storage, "crates.io:hatom", "9.0.0").unwrap();

    assert!(
        hatom::contract::migrate(c.deps.as_mut(), env.clone(), MigrateMsg {})
            .unwrap_err()
            .to_string()
            .contains("cannot migrate from crates.io:hatom 9.0.0")
    );

    cw2::set_contract_version(&mut c.deps.storage, "crates.io:other", "0.1.0").unwrap();

    assert!(
        hatom::contract::migrate(c.deps.as_mut(), env, MigrateMsg {})
            .unwrap_err()
            .to_string()
            .contains("cannot migrate from crates.io:other")
    );
}

/// 0.1.1 → this version: the version is the only change to the state.
#[test]
fn migrate_from_0_1_1_changes_only_the_version() {
    let mut c = Chain::new(2, &[5_000, 5_000]);
    let alice = c.addr("alice");
    c.mint(&alice, 100 * ATOM, None).unwrap();
    c.compound().unwrap();
    cw2::set_contract_version(&mut c.deps.storage, "crates.io:hatom", "0.1.1").unwrap();

    let before = c.snapshot().1;
    let env = c.env();
    hatom::contract::migrate(c.deps.as_mut(), env, MigrateMsg {}).unwrap();
    assert_eq!(
        cw2::get_contract_version(&c.deps.storage).unwrap().version,
        env!("CARGO_PKG_VERSION")
    );

    cw2::set_contract_version(&mut c.deps.storage, "crates.io:hatom", "0.1.1").unwrap();
    assert_eq!(c.snapshot().1, before);
    c.check_invariants();
}

/// Funds are taken by the three entries only; the bond denom sent anywhere else is refused (it
/// would be counted as rewards).
#[test]
fn only_the_entries_take_funds() {
    let mut c = Chain::new(2, &[5_000, 5_000]);
    let bot = c.addr("bot");

    c.give(&bot, BOND, ATOM);
    for m in [
        ExecuteMsg::Compound {},
        ExecuteMsg::ReportJailed { validator: val(0) },
        ExecuteMsg::Sweep { denom: "x".into() },
        ExecuteMsg::AcceptAdmin {},
    ] {
        assert!(c
            .exec(&bot, &[Coin::new(ATOM, BOND)], m)
            .unwrap_err()
            .contains("accept funds"));
    }
}
