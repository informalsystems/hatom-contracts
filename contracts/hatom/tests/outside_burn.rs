//! LST burned outside the contract: every operation books it as burned before it reads the books,
//! `migrate` too, and the supply check of `AssertInvariants` stays exact.

mod common;

use common::*;
use cosmwasm_std::{Coin, Decimal256, Response, Uint128, Uint256};
use hatom::msg::{ExecuteMsg, MigrateMsg};

fn chain3() -> Chain {
    let mut c = Chain::new(3, &[5_000, 3_000, 2_000]);
    let seed = c.addr("seed");

    c.mint(&seed, 1_000 * ATOM, None).unwrap();
    c
}

fn booked(res: &Response) -> Option<String> {
    res.attributes
        .iter()
        .find(|a| a.key == "outside_burned")
        .map(|a| a.value.clone())
}

/// A `MintFromLsm` of one share of v0.
fn deposit_share(c: &mut Chain, who: &cosmwasm_std::Addr, amount: u128) -> ExecResult {
    let d = format!("{}/950", val(0));

    c.give(who, &d, amount);
    c.exec(
        who,
        &[Coin::new(amount, d)],
        ExecuteMsg::MintFromLsm {
            recipient: None,
            min_out: None,
        },
    )
}

/// The operations: each takes in the outside burn once, as its first step.
type Op = fn(&mut Chain, &cosmwasm_std::Addr) -> ExecResult;

const OPS: [(&str, Op, u128); 5] = [
    ("mint_from_native", |c, a| c.mint(a, 10 * ATOM, None), 0),
    ("mint_from_lsm", |c, a| deposit_share(c, a, 10 * ATOM), 0),
    ("burn", |c, a| c.burn(a, 10 * ATOM, None), 10 * ATOM),
    (
        "compound",
        |c, _| {
            c.advance(3_600);
            c.compound()
        },
        0,
    ),
    (
        "set_fee",
        |c, _| {
            let fee_recipient = c.fee_recipient.to_string();
            c.admin(ExecuteMsg::SetFee {
                fee_bps: 500,
                fee_recipient,
            })
        },
        0,
    ),
];

#[test]
fn every_operation_books_an_outside_burn_once() {
    for (name, op, burns) in OPS {
        let mut c = chain3();
        let alice = c.addr("alice");
        c.mint(&alice, 1_000 * ATOM, None).unwrap();

        let (s0, r0) = (c.state(), c.rate());
        c.outside_burn(&alice, 100 * ATOM);

        // The rate divides by the supply: the burned units' value is the other holders' at once.
        let s1 = c.state();
        assert_eq!(s1.supply.u128(), s0.supply.u128() - 100 * ATOM, "{name}");
        assert_eq!(s1.holders_value, s0.holders_value, "{name}");
        assert_eq!(
            s1.exchange_rate,
            Decimal256::from_ratio(s1.holders_value, s1.supply),
            "{name}"
        );
        assert!(s1.exchange_rate > r0, "{name}");

        let res = op(&mut c, &alice).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(booked(&res).as_deref(), Some("100000000"), "{name}");
        let s2 = c.state();
        assert_eq!(
            s2.burned.u128(),
            s0.burned.u128() + 100 * ATOM + burns,
            "{name}"
        );
        assert!(s2.exchange_rate >= s1.exchange_rate, "{name}");
        c.check_invariants();

        // Booked once: the next operation finds the books right.
        let res = c.mint(&alice, ATOM, None).unwrap();
        assert_eq!(booked(&res), None, "{name}");
        assert_eq!(c.state().burned, s2.burned, "{name}");
        c.check_invariants();
    }
}

/// Without an outside burn, nothing is booked.
#[test]
fn consistent_books_book_nothing() {
    let mut c = chain3();
    let alice = c.addr("alice");

    for (name, op, _) in OPS {
        c.mint(&alice, 100 * ATOM, None).unwrap();
        let burned = c.state().burned;
        let res = op(&mut c, &alice).unwrap_or_else(|e| panic!("{name}: {e}"));

        assert_eq!(booked(&res), None, "{name}");
        assert!(c.state().burned >= burned, "{name}");
        c.check_invariants();
    }
}

/// Only the contract mints its denom: a supply above `minted − burned` is a bug, refused.
#[test]
fn a_supply_above_the_books_is_refused() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 100 * ATOM, None).unwrap();

    let denom = c.denom.clone();
    c.give(&alice, &denom, 5);
    let books = c.state();

    for (name, op, _) in OPS {
        let e = op(&mut c, &alice).unwrap_err();
        assert!(e.contains("above minted - burned"), "{name}: {e}");
        assert_eq!(c.state().burned, books.burned, "{name}");
    }

    let env = c.env();
    let e = hatom::contract::migrate(c.deps.as_mut(), env, MigrateMsg {}).unwrap_err();
    assert!(e.to_string().contains("above minted - burned"), "{e}");
}

/// The supply check stays exact: a supply that falls inside an operation more than the books
/// still reverts it.
#[test]
fn a_gap_inside_an_operation_still_fails() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 100 * ATOM, None).unwrap();

    c.st.borrow_mut().burn_skew = 1;
    let e = c.burn(&alice, 10 * ATOM, None).unwrap_err();
    assert!(e.contains("!= minted - burned"), "{e}");
    c.st.borrow_mut().burn_skew = 0;
    c.check_invariants();

    // AssertInvariants itself books nothing.
    c.outside_burn(&alice, ATOM);
    let me = c.me.clone();
    let s = c.state();
    let e = c
        .exec(
            &me,
            &[],
            ExecuteMsg::AssertInvariants {
                value_before: Uint256::zero(),
                supply_before: Uint128::zero(),
                idle_before: None,
            },
        )
        .unwrap_err();
    assert!(e.contains("!= minted - burned"), "{e}");
    assert_eq!(c.state().burned, s.burned);
}

/// The migration books an outside burn: the `State` query is right at once, and the next
/// operation books nothing more.
#[test]
fn migrate_books_an_outside_burn() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 100 * ATOM, None).unwrap();
    cw2::set_contract_version(&mut c.deps.storage, "crates.io:hatom", "0.1.0").unwrap();

    let s0 = c.state();
    c.outside_burn(&alice, 7 * ATOM);
    let env = c.env();
    let res = hatom::contract::migrate(c.deps.as_mut(), env, MigrateMsg {}).unwrap();

    assert_eq!(booked(&res).as_deref(), Some("7000000"));
    assert_eq!(c.state().burned.u128(), s0.burned.u128() + 7 * ATOM);
    c.check_invariants();
    assert_eq!(
        cw2::get_contract_version(&c.deps.storage).unwrap().version,
        env!("CARGO_PKG_VERSION")
    );

    let res = c.mint(&alice, ATOM, None).unwrap();
    assert_eq!(booked(&res), None);
    c.check_invariants();
}

/// With consistent books, the migration changes nothing.
#[test]
fn migrate_with_consistent_books_changes_nothing() {
    let mut c = chain3();
    let alice = c.addr("alice");
    c.mint(&alice, 100 * ATOM, None).unwrap();

    let before = c.snapshot().1;
    let env = c.env();
    let res = hatom::contract::migrate(c.deps.as_mut(), env, MigrateMsg {}).unwrap();

    assert_eq!(booked(&res), None);
    assert_eq!(c.snapshot().1, before);
}
