//! Flows on the mocked chain (tests/common): the value formula, the lock, the fee on every
//! reading, the K caps, and the invariants.

mod common;

use common::*;
use cosmwasm_std::{Coin, Decimal256, Uint128};
use hatom::msg::{Allocation, BurnSimulation, ExecuteMsg, MintSimulation, QueryMsg};
use hatom::state::OP_GUARD;

fn chain3() -> Chain {
    let mut c = Chain::new(3, &[5_000, 3_000, 2_000]);
    let seed = c.addr("seed");

    c.mint(&seed, 1_000 * ATOM, None).unwrap();
    c
}

fn dec(s: &str) -> Decimal256 {
    s.parse().unwrap()
}

#[test]
fn mint_compound_burn() {
    let mut c = chain3();
    c.check_invariants();

    let alice = c.addr("alice");

    c.mint(&alice, 10_000 * ATOM, None).unwrap();

    c.check_invariants();

    let r0 = c.rate();

    c.advance(12_600);

    c.check_invariants();
    // Nothing is in the rate before a reading.
    assert_eq!(c.rate(), r0);

    let res = c.compound().unwrap();
    c.check_invariants();
    assert!(attr(&res, "rewards").parse::<u128>().unwrap() > 0);
    assert_eq!(attr(&res, "estimate_shortfall_uncovered"), "0");

    // The true-up is locked: the rate hasn't jumped…
    let r1 = c.rate();
    assert!(r1 >= r0 && r1 - r0 < dec("0.000001"), "{r0} -> {r1}");

    // …and it's released linearly over the interval.
    c.advance(6_300);
    let r2 = c.rate();

    c.advance(6_300);
    let r3 = c.rate();
    assert!(r2 > r1 && r3 > r2);

    let (d1, d2) = (r2 - r1, r3 - r2);
    assert!(
        d1 * dec("0.99") <= d2 && d2 <= d1 * dec("1.01"),
        "{d1} {d2}"
    );

    let bal = c.lst(&alice);

    c.burn(&alice, bal / 2, None).unwrap();

    c.check_invariants();
}

/// The fee is charged on every exact reading, once, and minted to the fee recipient: its new
/// units are worth exactly the fee.
#[test]
fn the_fee_is_charged_once_on_every_reading() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 30_000 * ATOM, None).unwrap();
    c.advance(12_600);
    c.compound().unwrap();
    let fr = c.fee_recipient.clone();
    let (mut total_rewards, mut fee_value) = (0u128, 0u128);

    for _ in 0..6 {
        c.advance(12_600);
        let before = c.lst(&fr);
        let res = c.compound().unwrap();
        c.check_invariants();

        let rewards: u128 = attr(&res, "rewards").parse().unwrap();
        let fee: u128 = attr(&res, "fee").parse().unwrap();
        assert_eq!(fee, rewards / 10, "10% of the rewards");

        let minted = c.lst(&fr) - before;
        assert_eq!(attr(&res, "fee_minted"), minted.to_string());

        // Worth the fee at the rate after the Compound.
        let value: u128 =
            Uint128::try_from((Decimal256::from_ratio(minted, 1u128) * c.rate()).to_uint_floor())
                .unwrap()
                .u128();
        assert!(
            value.abs_diff(fee) <= 2 + fee / 100_000,
            "fee units worth {value}, fee {fee}"
        );

        total_rewards += rewards;
        fee_value += fee;
    }

    assert!(fee_value.abs_diff(total_rewards / 10) <= 6);
}

/// An auto-claim (a pinned mint into a validator with pending rewards) is locked at its holders'
/// share: the rate doesn't jump.
#[test]
fn auto_claims_true_up_into_the_lock() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 10_000 * ATOM, None).unwrap();
    c.advance(12_600);
    c.compound().unwrap();
    c.advance(100_000);
    let locked0 = c.state().locked;
    let r0 = c.rate();
    let pending = c.st.borrow().pending_of(c.me.as_str(), &val(1));
    assert!(pending > 0);

    let bob = c.addr("bob");
    let res = c.mint(&bob, 100 * ATOM, Some(1)).unwrap();
    assert_eq!(attr(&res, "auto_claimed"), pending.to_string());
    c.check_invariants();

    let s = c.state();
    assert!(s.locked > locked0, "the claim is locked");
    assert_eq!(s.unfeed.u128(), pending, "and not through the fee yet");

    let r1 = c.rate();
    assert!(r1 >= r0 && r1 - r0 < dec("0.000001"), "{r0} -> {r1}");

    // The next Compound takes the fee on it.
    let res = c.compound().unwrap();
    assert!(attr(&res, "rewards").parse::<u128>().unwrap() >= pending);
    assert!(c.state().unfeed.is_zero());
}

/// Compound: anyone, at any time, no reward; a second one in the same block reads nothing new.
#[test]
fn compound_is_open_and_pays_no_caller() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 100_000 * ATOM, None).unwrap();
    c.compound().unwrap();
    c.advance(6);
    let bot = c.addr("bot");
    let res = c.compound().unwrap();
    assert!(attr(&res, "rewards").parse::<u128>().unwrap() > 0);
    assert_eq!(c.bal(&bot, BOND), 0, "no caller reward");

    let res = c.compound().unwrap();
    assert_eq!(attr(&res, "rewards"), "0");
    c.check_invariants();
}

/// A coin of another denom in the pending rewards (donated to a validator's rewards pool, above
/// `Decimal256`'s maximum) doesn't stop Compound: only the bond denom's amounts are read, floored.
#[test]
fn a_huge_foreign_reward_coin_does_not_stop_compound() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 100_000 * ATOM, None).unwrap();
    c.compound().unwrap();
    let me = c.me.to_string();
    {
        let mut st = c.st.borrow_mut();
        for v in &c.validators {
            st.pending.remove(&(me.clone(), v.clone()));
        }
        // 1234.9 of the bond denom, next to 10^68 of a tokenfactory coin (18 decimals, a DecCoin).
        st.pending
            .insert((me.clone(), c.validators[0].clone()), 12_349 * SCALE / 10);
        st.foreign_rewards.insert(
            (me.clone(), c.validators[0].clone()),
            vec![(
                "factory/cosmos1donor/huge".to_string(),
                format!("1{}.{}", "0".repeat(68), "0".repeat(18)),
            )],
        );
    }
    // The typed query fails on it: every amount is read as a `Decimal256`.
    assert!(c
        .deps
        .as_ref()
        .querier
        .query_delegation_total_rewards(c.me.clone())
        .is_err());

    let res = c.compound().unwrap();
    assert_eq!(attr(&res, "rewards"), "1234");
    assert_eq!(c.st.borrow().pending_of(&me, &c.validators[0]), 0);
    c.check_invariants();
}

/// A true-up is released over the time since the last Compound, at least the floor.
#[test]
fn a_long_gap_is_released_over_the_gap() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 100_000 * ATOM, None).unwrap();
    c.compound().unwrap();
    // A week without a Compound: released over a week.
    c.advance(7 * 86_400);
    c.compound().unwrap();
    let l0 = c.state().locked.u128();

    c.advance(86_400);
    let l1 = c.state().locked.u128();
    assert!(
        l1 > l0 * 85 / 100 && l1 < l0 * 86 / 100,
        "a seventh released in a day: {l0} -> {l1}"
    );

    // Every block: released over the floor (12,600 s).
    c.advance(6);
    c.compound().unwrap();
    let a = hatom::state::ACCOUNTING
        .load(c.deps.as_ref().storage)
        .unwrap();
    assert_eq!(
        a.lock.locked_until.seconds(),
        T0 + 14 * 86_400,
        "the long window isn't shortened"
    );
}

/// An atomic mint → Compound → burn leaves the actor no better off.
#[test]
fn the_sandwich_is_unprofitable() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 50_000 * ATOM, None).unwrap();
    c.advance(12_600);
    let whale = c.addr("whale");
    let x = 1_000_000 * ATOM;

    c.mint(&whale, x, None).unwrap();
    c.compound().unwrap();
    let units = c.lst(&whale);

    c.burn(&whale, units, None).unwrap();
    // Paid out in LSM shares: their value, at 1 share = 1 bond denom.
    let st = c.st.borrow();
    let out: u128 = st
        .bank
        .iter()
        .filter(|((a, d), _)| a == whale.as_str() && d.contains('/'))
        .map(|(_, v)| *v)
        .sum();
    assert!(
        out <= x,
        "the whale made {} from the sandwich",
        out as i128 - x as i128
    );
}

/// The K caps: a default mint and an automatic burn touch at most `default_legs` validators
/// (more for a burn only if they can't cover it); `max_legs` asks for more.
#[test]
fn fan_out_is_capped() {
    let mut c = Chain::new(10, &[1_000; 10]);
    let seed = c.addr("seed");

    c.mint(&seed, 2_000 * ATOM, None).unwrap();
    let alice = c.addr("alice");
    let sim: MintSimulation = c.q(QueryMsg::SimulateMintNative {
        amount: Uint128::new(5_000 * ATOM),
        validator: None,
        max_legs: None,
    });
    assert_eq!(sim.allocation.len(), 4);

    c.mint(&alice, 5_000 * ATOM, None).unwrap();
    let sim: MintSimulation = c.q(QueryMsg::SimulateMintNative {
        amount: Uint128::new(5_000 * ATOM),
        validator: None,
        max_legs: Some(10),
    });
    assert!(sim.allocation.len() > 4);

    c.give(&alice, BOND, 5_000 * ATOM);
    c.exec(
        &alice,
        &[Coin::new(5_000 * ATOM, BOND)],
        ExecuteMsg::MintFromNative {
            validator: None,
            recipient: None,
            max_legs: Some(10),
            min_out: None,
        },
    )
    .unwrap();
    let b: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(100 * ATOM),
        max_legs: None,
        split: None,
    });
    assert!(b.allocation.len() <= 4);

    // A large burn extends past the 4 most over-weight until it's covered.
    let big = c.lst(&alice) * 9 / 10;
    let b: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(big),
        max_legs: None,
        split: None,
    });
    assert!(b.allocation.len() > 4);

    c.burn(&alice, big, None).unwrap();

    c.check_invariants();
}

/// No operation starts while another is between its execute and its AssertInvariants, and only
/// the contract itself sends `AssertInvariants`.
#[test]
fn the_guard_blocks_reentry() {
    let mut c = chain3();

    OP_GUARD.save(c.deps.as_mut().storage, &()).unwrap();
    let alice = c.addr("alice");
    assert!(c
        .mint(&alice, ATOM, None)
        .unwrap_err()
        .contains("in progress"));
    assert!(c.compound().unwrap_err().contains("in progress"));
    assert!(c
        .admin(ExecuteMsg::SetFee {
            fee_bps: 0,
            fee_recipient: alice.to_string()
        })
        .unwrap_err()
        .contains("in progress"));

    OP_GUARD.remove(c.deps.as_mut().storage);
    c.mint(&alice, ATOM, None).unwrap();

    assert!(!OP_GUARD.exists(c.deps.as_ref().storage));

    let msg = ExecuteMsg::AssertInvariants {
        value_before: Default::default(),
        supply_before: Uint128::zero(),
        idle_before: None,
    };
    assert_eq!(c.exec(&alice, &[], msg).unwrap_err(), "unauthorized");
}

/// A deposit of several LSM shares is priced once and minted once, exactly as `SimulateDeposit`
/// quotes it.
#[test]
fn a_multi_share_deposit_is_priced_once() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 10_000 * ATOM, None).unwrap();
    let (d0, d2) = (format!("{}/900", val(0)), format!("{}/901", val(2)));

    c.give(&alice, &d0, 300 * ATOM);
    c.give(&alice, &d2, 700 * ATOM);
    let sim: MintSimulation = c.q(QueryMsg::SimulateDeposit {
        shares: vec![
            Allocation {
                validator: val(0),
                amount: Uint128::new(300 * ATOM),
            },
            Allocation {
                validator: val(2),
                amount: Uint128::new(700 * ATOM),
            },
        ],
    });
    let before = c.lst(&alice);
    let res = c
        .exec(
            &alice,
            &[Coin::new(300 * ATOM, &d0), Coin::new(700 * ATOM, &d2)],
            ExecuteMsg::MintFromLsm {
                recipient: None,
                min_out: None,
            },
        )
        .unwrap();
    assert_eq!(res.messages.len(), 3, "two redeems and the invariant check");
    assert_eq!(c.lst(&alice) - before, sim.minted.u128());
    c.check_invariants();
}

/// A `MintFromLsm` of `n` shares of v0, 10 units each.
fn deposit_shares(c: &mut Chain, who: &cosmwasm_std::Addr, n: u64) -> ExecResult {
    let funds: Vec<Coin> = (0..n)
        .map(|k| {
            let d = format!("{}/{}", val(0), 950 + k);
            c.give(who, &d, 10 * ATOM);
            Coin::new(10 * ATOM, d)
        })
        .collect();
    c.exec(
        who,
        &funds,
        ExecuteMsg::MintFromLsm {
            recipient: None,
            min_out: None,
        },
    )
}

/// On a validator whose tokens/shares ratio is not 1, each redeem leaves the contract up to 1
/// above the reply's amount it books (its part of the fraction the redeem's unbond truncates):
/// `AssertInvariants` allows 1 more upward per share redeemed, so a deposit of many shares of one
/// validator succeeds; anything beyond still reverts.
#[test]
fn many_redeems_of_one_validator_are_within_the_tolerance() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 10_000 * ATOM, None).unwrap();

    c.st.borrow_mut().redeem_dust = 1;
    let res = deposit_shares(&mut c, &alice, 5).unwrap();
    assert_ne!(attr(&res, "minted"), "0");
    assert_eq!(books(&c, 0).0, books(&c, 0).1);
    // The count is the operation's: the next one has the plain tolerance.
    assert!(!hatom::state::REDEEMS.has(&c.deps.storage, &val(0)));
    c.st.borrow_mut().delegate_skew = 3;
    assert!(c
        .mint(&alice, ATOM, Some(0))
        .unwrap_err()
        .contains("above the expected"));
    c.st.borrow_mut().delegate_skew = 0;

    // 5 shares, 2 each: 10 above, past 2 + 5.
    c.st.borrow_mut().redeem_dust = 2;
    let e = deposit_shares(&mut c, &alice, 5).unwrap_err();
    assert!(e.contains("above the expected"), "{e}");
    c.check_invariants();
}

/// A cycler who enters just before each Compound and exits a release window later gains at most
/// a fraction of a bps per cycle.
#[test]
fn a_cycler_gains_next_to_nothing() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 100_000 * ATOM, None).unwrap();
    c.advance(12_600);
    c.compound().unwrap();
    let cycler = c.addr("cycler");
    let x = 100_000 * ATOM;
    let mut total_in = 0u128;

    for _ in 0..5 {
        c.advance(12_600 - 60);
        c.mint(&cycler, x, None).unwrap();
        total_in += x;
        c.advance(60);
        c.compound().unwrap();
        c.advance(12_600 - 60);
        let units = c.lst(&cycler);

        c.burn(&cycler, units, None).unwrap();
        c.advance(60);
        c.compound().unwrap();
    }
    let st = c.st.borrow();
    let out: u128 = st
        .bank
        .iter()
        .filter(|((a, d), _)| a == cycler.as_str() && d.contains('/'))
        .map(|(_, v)| *v)
        .sum();
    let gain_bps = (out as f64 - total_in as f64) / total_in as f64 * 10_000.0;
    assert!(gain_bps < 0.5, "cycler gained {gain_bps} bps per cycle");
}

/// Exits are through LSM shares only: while the chain refuses `MsgTokenizeShares` (x/liquid
/// removed, or a liquid cap full), a burn reverts whole: no fee, no burn, no pricing, the rate and
/// the invariants as they were. Deposits and Compounds go on, and exits work again as soon as
/// tokenization does.
#[test]
fn an_exit_fails_whole_while_the_chain_does_not_tokenize() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 10_000 * ATOM, None).unwrap();
    c.advance(12_600);
    c.compound().unwrap();
    let denom = c.denom.clone();
    let (held, supply, rate) = (c.lst(&alice), c.st.borrow().supply[&denom], c.rate());

    c.st.borrow_mut().tokenize_down = true;

    assert!(c.burn(&alice, 100 * ATOM, None).is_err());
    assert!(c.burn(&alice, 100 * ATOM, Some(0)).is_err());
    assert_eq!(
        (c.lst(&alice), c.st.borrow().supply[&denom], c.rate()),
        (held, supply, rate)
    );
    assert!(!OP_GUARD.exists(c.deps.as_ref().storage));
    c.check_invariants();

    c.mint(&alice, ATOM, None).unwrap();
    c.advance(12_600);
    c.compound().unwrap();

    c.check_invariants();

    c.st.borrow_mut().tokenize_down = false;

    assert_eq!(
        attr(&c.burn(&alice, 100 * ATOM, None).unwrap(), "action"),
        "burn"
    );
    assert_eq!(
        attr(&c.burn(&alice, 100 * ATOM, Some(0)).unwrap(), "action"),
        "burn"
    );
    c.check_invariants();
}

/// A slash is reported, the books re-synced, and the rate check holds (the loss is the
/// holders', taken from the lock first).
#[test]
fn a_slash_is_resynced() {
    let mut c = chain3();
    let alice = c.addr("alice");

    c.mint(&alice, 10_000 * ATOM, None).unwrap();
    let r0 = c.rate();

    let before = books(&c, 0).0;
    c.slash(0, 100);
    // The next operation reports it at its start (the drop is the chain's, before the operation),
    // and goes on.
    let res = c.mint(&alice, ATOM, Some(1)).unwrap();
    assert_eq!(attr(&res, "slashed_validator"), val(0));
    assert_eq!(attr(&res, "slashed_amount"), (before / 100).to_string());
    assert_ne!(attr(&res, "minted"), "0");
    assert!(c.rate() < r0);
    assert_eq!(books(&c, 0).0, books(&c, 0).1);
    c.check_invariants();
}

/// A validator's delegation and the contract's books for it (`expected`).
fn books(c: &Chain, i: usize) -> (u128, u128) {
    let b: hatom::msg::BasketResponse = c.q(QueryMsg::Basket {});
    let v = b.validators.iter().find(|b| b.validator == val(i)).unwrap();
    (v.delegated.u128(), v.expected.u128())
}

/// The rounding dust other delegators' unbonds and tokenizes leave on a validator whose
/// tokens/shares ratio is not 1 raises the contract's delegation between operations, by any
/// amount: every operation accepts it at its start, reports it and re-syncs the books, and the
/// holders get it (no fee).
#[test]
fn dust_drift_is_accepted_at_the_start_of_every_operation() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 10_000 * ATOM, None).unwrap();

    let mut rate = c.rate();
    let drift = |c: &mut Chain, i: usize| {
        c.dust(i, 100);
        assert_eq!(books(c, i).0, books(c, i).1 + 100);
    };
    let check = |c: &Chain, res: &cosmwasm_std::Response, i: usize, rate: &mut Decimal256| {
        assert_eq!(attr(res, "drift_validator"), val(i));
        assert_eq!(attr(res, "drift_amount"), "100");
        assert!(!res.attributes.iter().any(|a| a.key == "slashed_validator"));
        let (d, e) = books(c, i);
        assert_eq!(d, e);
        assert!(c.rate() >= *rate);
        *rate = c.rate();
        c.check_invariants();
    };

    drift(&mut c, 0);
    c.advance(12_600);
    let res = c.compound().unwrap();
    check(&c, &res, 0, &mut rate);

    drift(&mut c, 1);
    let res = c.mint(&alice, ATOM, None).unwrap();
    check(&c, &res, 1, &mut rate);

    drift(&mut c, 2);
    let res = c.burn(&alice, 100 * ATOM, None).unwrap();
    check(&c, &res, 2, &mut rate);

    drift(&mut c, 0);
    let res = c.burn(&alice, 100 * ATOM, Some(0)).unwrap();
    check(&c, &res, 0, &mut rate);

    // `SetFee` charges the fee on `U` as an operation.
    drift(&mut c, 1);
    let fee_recipient = c.addr("fees").to_string();
    let res = c
        .admin(ExecuteMsg::SetFee {
            fee_bps: 1_000,
            fee_recipient,
        })
        .unwrap();
    check(&c, &res, 1, &mut rate);

    // Nothing changed since the last operation: nothing reported, nothing re-synced.
    let res = c.mint(&alice, ATOM, None).unwrap();
    assert!(!res.attributes.iter().any(|a| a.key == "drift_validator"));
}

/// `AssertInvariants` checks the operation's own changes against the chain, both ways: a
/// delegation the chain books 3 units above or below what the operation sent reverts it.
#[test]
fn an_operations_own_delegations_are_checked_both_ways() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 10_000 * ATOM, None).unwrap();

    for (skew, word) in [(3, "above"), (-3, "below")] {
        c.st.borrow_mut().delegate_skew = skew;
        let e = c.mint(&alice, ATOM, Some(0)).unwrap_err();
        assert!(e.contains(&format!("{word} the expected")), "{e}");

        c.advance(12_600);
        let e = c.compound().unwrap_err();
        assert!(e.contains(&format!("{word} the expected")), "{e}");
    }

    // Within the rounding tolerance either way, and exact: accepted.
    for skew in [2, -2, 0] {
        c.st.borrow_mut().delegate_skew = skew;
        c.mint(&alice, ATOM, Some(0)).unwrap();
        assert_eq!(books(&c, 0).0, books(&c, 0).1);
    }
    c.check_invariants();
}

/// `SetBasket` keeps a removed validator by the chain's delegation, not the books: one holding
/// dust the books don't show yet stays at weight 0 in the valuation, and a burn drains it to
/// exactly 0 and drops it.
#[test]
fn a_removed_validator_holding_dust_stays_until_drained() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 10_000 * ATOM, None).unwrap();

    let two = |w0, w1| {
        vec![
            hatom::msg::BasketEntry {
                validator: val(0),
                weight_bps: w0,
            },
            hatom::msg::BasketEntry {
                validator: val(1),
                weight_bps: w1,
            },
        ]
    };

    // The chain holds a delegation to v2 its books show as 0 (as dust arrived since the books
    // last read it would).
    let held = books(&c, 2).0;
    let mut s = hatom::state::BASKET.load(&c.deps.storage, &val(2)).unwrap();
    s.expected = Uint128::zero();
    hatom::state::BASKET
        .save(&mut c.deps.storage, &val(2), &s)
        .unwrap();
    assert!(held > 0);

    c.admin(ExecuteMsg::SetBasket {
        basket: two(6_000, 4_000),
    })
    .unwrap();
    let b: hatom::msg::BasketResponse = c.q(QueryMsg::Basket {});
    let v2 = b.validators.iter().find(|v| v.validator == val(2)).unwrap();
    assert_eq!((v2.weight_bps, v2.delegated.u128()), (0, held));

    // The next operation re-syncs its books; the burn drains it by the chain's figure.
    let res = c.burn(&alice, 4_000 * ATOM, None).unwrap();
    assert_eq!(attr(&res, "drift_validator"), val(2));
    assert_eq!(attr(&res, "drift_amount"), held.to_string());
    let b: hatom::msg::BasketResponse = c.q(QueryMsg::Basket {});
    assert!(b.validators.iter().all(|v| v.validator != val(2)));
    assert_eq!(c.st.borrow().delegation(c.me.as_str(), &val(2)), 0);
    c.check_invariants();
}

/// A whale's position in an equal basket, with the imbalance budget set at its cap (1% of the
/// delegations), as penalties would have filled it.
fn chain_at_cap() -> (Chain, cosmwasm_std::Addr) {
    let mut c = Chain::new(4, &[2_500; 4]);
    let whale = c.addr("whale");

    c.mint(&whale, 1_000_000 * ATOM, None).unwrap();
    let cap = c.state().delegated.multiply_ratio(100u128, 10_000u128);
    set_budget(&mut c, cap);
    (c, whale)
}

fn set_budget(c: &mut Chain, budget: Uint128) {
    hatom::state::ACCOUNTING
        .update(&mut c.deps.storage, |mut a| -> cosmwasm_std::StdResult<_> {
            a.imbalance_budget = budget;
            Ok(a)
        })
        .unwrap();
}

fn budget_and_lock(c: &Chain) -> (Uint128, hatom::accrual::Lock) {
    let a = hatom::state::ACCOUNTING
        .load(c.deps.as_ref().storage)
        .unwrap();
    (a.imbalance_budget, a.lock)
}

/// The budget at its cap and a burn of half the pool: the cap falls with the delegations, and the
/// excess goes to the lock, released over the release time; the rate doesn't jump.
#[test]
fn a_capped_budget_is_released_through_the_lock_on_a_large_burn() {
    let (mut c, whale) = chain_at_cap();
    let s0 = c.state();
    let r0 = c.rate();
    assert!(s0.locked.is_zero());

    let res = c.burn(&whale, c.lst(&whale) / 2, None).unwrap();
    let fee: u128 = attr(&res, "imbalance_fee").parse().unwrap();
    let rebate: u128 = attr(&res, "imbalance_rebate").parse().unwrap();
    c.check_invariants();

    // The budget is at the cap of the delegations left; the rest of it is locked.
    let s1 = c.state();
    let cap = s1.delegated.multiply_ratio(100u128, 10_000u128);
    let excess = s0.imbalance_budget.u128() + fee - rebate - cap.u128();
    assert!(excess > 4_000 * ATOM, "about half the budget: {excess}");
    assert_eq!(s1.imbalance_budget, cap);
    assert_eq!(s1.locked.u128(), excess);
    let (budget, lock) = budget_and_lock(&c);
    assert_eq!((budget, lock.locked.u128()), (cap, excess));

    let r1 = c.rate();
    assert!(r1 >= r0 && r1 - r0 < dec("0.000001"), "{r0} -> {r1}");

    // Released linearly over the floor (12,600 s): half, then all.
    c.advance(6_300);
    let r2 = c.rate();
    c.advance(6_300);
    let r3 = c.rate();
    let full = Decimal256::from_ratio(excess, s1.supply);
    assert!(r2 > r1 && r3 > r2);
    assert!(
        r3 - r1 <= full && full - (r3 - r1) < dec("0.000001"),
        "{r1} -> {r3}"
    );
    assert!(
        (r2 - r1) * Decimal256::from_ratio(2u128, 1u128) <= r3 - r1 + dec("0.000001")
            && (r2 - r1) * Decimal256::from_ratio(2u128, 1u128) + dec("0.000001") >= r3 - r1,
        "linear: {r1} {r2} {r3}"
    );
}

/// A mint before and a burn after the whale's burn, in the same block, gain nothing.
#[test]
fn no_sandwich_around_a_large_burn_at_the_cap() {
    let (mut c, whale) = chain_at_cap();
    let eve = c.addr("eve");
    let half = c.lst(&whale) / 2;
    let stake = 250_000 * ATOM;

    c.mint(&eve, stake, None).unwrap();
    c.burn(&whale, half, None).unwrap();
    let res = c.burn(&eve, c.lst(&eve), None).unwrap();
    c.check_invariants();

    let out: u128 = attr(&res, "out").parse().unwrap();
    assert!(out <= stake + 2, "the sandwich got {out} for {stake}");
}

/// The delegations fall outside an operation (a slash): no reading releases the excess at once,
/// and the next operation moves it to the lock at its start.
#[test]
fn a_slash_moves_the_excess_at_the_next_operation() {
    let (mut c, whale) = chain_at_cap();
    let s0 = c.state();

    c.slash(0, 1_000);
    let s1 = c.state();
    let slashed = s0.delegated - s1.delegated;
    let cap = s1.delegated.multiply_ratio(100u128, 10_000u128);
    let excess = s0.imbalance_budget - cap;
    assert!(!excess.is_zero());

    // The `Rate` query: the holders lose the slash, and nothing more is counted before the lock
    // releases it.
    let rate: hatom::msg::RateResponse = c.q(QueryMsg::Rate {});
    assert_eq!(
        rate.holders_value,
        s0.holders_value - cosmwasm_std::Uint256::from(slashed)
    );
    assert_eq!((s1.imbalance_budget, s1.locked), (cap, excess));
    // Nothing is stored before an operation.
    assert_eq!(budget_and_lock(&c).0, s0.imbalance_budget);
    assert!(budget_and_lock(&c).1.locked.is_zero());

    // The next operation (a mint onto another validator) moves the excess at its start.
    c.mint(&whale, ATOM, Some(1)).unwrap();
    c.check_invariants();
    let (budget, lock) = budget_and_lock(&c);
    assert_eq!(lock.locked, excess);
    assert_eq!(lock.locked_at.seconds(), T0);
    assert_eq!(lock.locked_until.seconds(), T0 + 12_600);
    assert!(budget <= c.state().delegated.multiply_ratio(100u128, 10_000u128));

    c.advance(12_600);
    assert!(c.state().locked.is_zero());
}

/// A budget below its cap: nothing moves.
#[test]
fn a_budget_below_its_cap_stays() {
    let (mut c, whale) = chain_at_cap();
    let budget = c.state().imbalance_budget.multiply_ratio(1u128, 4u128);
    set_budget(&mut c, budget);

    let res = c.burn(&whale, c.lst(&whale) / 2, None).unwrap();
    let fee: u128 = attr(&res, "imbalance_fee").parse().unwrap();
    let rebate: u128 = attr(&res, "imbalance_rebate").parse().unwrap();
    let s = c.state();
    assert!(s.locked.is_zero());
    assert_eq!(s.imbalance_budget.u128(), budget.u128() + fee - rebate);
    assert!(budget_and_lock(&c).1.locked.is_zero());
}
