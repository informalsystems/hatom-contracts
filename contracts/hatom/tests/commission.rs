//! The commission maximum: no new stake onto a validator above it (default mints, Compound,
//! pinned mints, LSM deposits), and rebates off while a weighted one is above it (it is still
//! bonded: no jail record), and from a Compound that saw it there until the cooldown after the
//! first Compound that sees it back under (the commission hold).

mod common;

use common::*;
use cosmwasm_std::{Coin, Uint128};
use hatom::msg::{
    Allocation, BasketEntry, BasketResponse, BurnSimulation, ExecuteMsg, MintSimulation, QueryMsg,
};

const HIGH: u32 = 9_000;

/// Four validators at 25% each, a seed holder, and v0 at 90% commission (the maximum is 20%),
/// past the creation's rebate cooldown.
fn chain() -> Chain {
    let mut c = Chain::new(4, &[2_500; 4]);
    let seed = c.addr("seed");

    c.mint(&seed, 1_000 * ATOM, None).unwrap();
    c.set_commission(0, HIGH);
    c.advance(3_601);
    c
}

fn delegated(c: &Chain, v: usize) -> u128 {
    c.st.borrow().delegation(c.me.as_str(), &val(v))
}

fn deposit(c: &mut Chain, who: &cosmwasm_std::Addr, v: usize, amount: u128) -> ExecResult {
    let share = format!("{}/7", val(v));

    c.give(who, &share, amount);
    c.exec(
        who,
        &[Coin::new(amount, share)],
        ExecuteMsg::MintFromLsm {
            recipient: None,
            min_out: None,
        },
    )
}

fn not_mintable(v: usize) -> String {
    format!(
        "validator {} is not bonded, or above the commission maximum",
        val(v)
    )
}

#[test]
fn a_default_mint_skips_a_validator_above_the_maximum() {
    let mut c = chain();
    let alice = c.addr("alice");
    // Four validators, four legs: under the maximum, v0 would be a target.
    let before = delegated(&c, 0);
    let sim: MintSimulation = c.q(QueryMsg::SimulateMintNative {
        amount: Uint128::new(1_000 * ATOM),
        validator: None,
        max_legs: None,
    });
    assert!(
        sim.allocation.iter().all(|a| a.validator != val(0)),
        "{sim:?}"
    );
    assert_eq!(sim.allocation.len(), 3);

    let res = c.mint(&alice, 1_000 * ATOM, None).unwrap();
    assert_eq!(attr(&res, "minted"), sim.minted.to_string());
    assert_eq!(delegated(&c, 0), before);
    assert!((1..4).all(|v| delegated(&c, v) > before));
    c.check_invariants();

    // Back under the maximum, it is a target again.
    c.set_commission(0, 500);
    c.mint(&alice, 1_000 * ATOM, None).unwrap();

    assert!(delegated(&c, 0) > before);
}

#[test]
fn compound_skips_a_validator_above_the_maximum() {
    let mut c = chain();
    let before = delegated(&c, 0);

    c.advance(86_400);
    let pending_v0 =
        c.st.borrow()
            .pending
            .get(&(c.me.to_string(), val(0)))
            .copied()
            .unwrap_or(0);
    assert!(pending_v0 > 0);

    let res = c.compound().unwrap();
    assert_ne!(attr(&res, "delegated"), "0");
    // Its rewards are claimed (withdrawn) like every validator's, and delegated elsewhere.
    assert_eq!(
        c.st.borrow()
            .pending
            .get(&(c.me.to_string(), val(0)))
            .copied()
            .unwrap_or(0),
        0
    );
    assert_eq!(delegated(&c, 0), before);
    assert!((1..4).all(|v| delegated(&c, v) > before));
    c.check_invariants();
}

/// Above the commission maximum, rebates are off (as out of the set), on every entry and in
/// `State`; back under it, they are on again once the hold has ended (`rebate_cooldown_s` from the
/// first Compound that sees it back at or under the maximum). It opens no jail record (it is still
/// bonded).
#[test]
fn a_validator_above_the_maximum_pauses_rebates() {
    let mut c = chain();
    assert!(c.state().rebates_paused);

    let alice = c.addr("alice");
    // A pinned mint onto v1 fills the budget with its penalty; v2 and v3 are now under-weight.
    let res = c.mint(&alice, 300 * ATOM, Some(1)).unwrap();
    assert_ne!(attr(&res, "imbalance_fee"), "0");

    let res = c.mint(&alice, 50 * ATOM, Some(2)).unwrap();
    assert_eq!(attr(&res, "imbalance_rebate"), "0", "a pinned mint");

    let res = deposit(&mut c, &alice, 3, 50 * ATOM).unwrap();
    assert_eq!(attr(&res, "imbalance_rebate"), "0", "an LSM deposit");

    let shares = vec![Allocation {
        validator: val(3),
        amount: Uint128::new(10 * ATOM),
    }];
    let sim: MintSimulation = c.q(QueryMsg::SimulateDeposit {
        shares: shares.clone(),
    });
    assert!(sim.imbalance_rebate.is_zero(), "the deposit simulation");

    let sim: MintSimulation = c.q(QueryMsg::SimulateMintNative {
        amount: Uint128::new(10 * ATOM),
        validator: Some(val(3)),
        max_legs: None,
    });
    assert!(sim.imbalance_rebate.is_zero(), "the mint simulation");

    // A burn from the over-weight v1.
    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(10 * ATOM),
        max_legs: None,
        split: Some(one_leg(1)),
    });
    assert!(quote.imbalance_rebate.is_zero(), "the burn simulation");

    let res = c.burn(&alice, 10 * ATOM, Some(1)).unwrap();
    assert_eq!(attr(&res, "imbalance_rebate"), "0", "a burn");

    // No jail record: a report finds it bonded.
    let res = c.exec(&alice, &[], ExecuteMsg::ReportJailed { validator: val(0) });
    assert!(res
        .unwrap_err()
        .contains("is bonded and has no jail report"));

    c.compound().unwrap();

    assert!(c.st.borrow().validators[&val(0)].bonded);
    assert!(c.state().rebates_paused);
    c.check_invariants();

    // Back at the maximum (the bound is mintable), rebates are on again after the hold (a
    // Compound sees it there, then the cooldown): the same operations pay one.
    c.set_commission(0, 2_000);

    assert!(c.state().rebates_paused);

    c.compound().unwrap();
    c.advance(3_600);

    assert!(!c.state().rebates_paused);

    let sim: MintSimulation = c.q(QueryMsg::SimulateDeposit { shares });
    assert!(!sim.imbalance_rebate.is_zero(), "the deposit simulation");

    let res = c.mint(&alice, 10 * ATOM, Some(3)).unwrap();
    assert_ne!(attr(&res, "imbalance_rebate"), "0", "a pinned mint");

    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(10 * ATOM),
        max_legs: None,
        split: Some(one_leg(1)),
    });
    assert!(!quote.imbalance_rebate.is_zero(), "the burn simulation");

    // Above it again, off again.
    c.set_commission(0, 2_001);

    assert!(c.state().rebates_paused);

    let res = c.mint(&alice, 10 * ATOM, Some(3)).unwrap();
    assert_eq!(attr(&res, "imbalance_rebate"), "0");
    c.check_invariants();
}

/// The harvest: with v0 above the maximum, Compound and the others' default mints skip it,
/// so its share drifts under its weight; a cycler mints by default, waits a Compound and burns by
/// the default plan (from the over-weight validators). Rebates are off: it earns none, and pays
/// its penalty. With v0 under the maximum at the burn, the same burn would be paid a rebate.
#[test]
fn the_drift_of_a_validator_above_the_maximum_pays_no_rebate() {
    let mut c = chain();
    let (others, cycler) = (c.addr("others"), c.addr("cycler"));

    // Ten days of the others' default mints and Compounds: v0 falls under its weight, and the
    // others' penalties fill the pool.
    for _ in 0..10 {
        c.mint(&others, 2_000 * ATOM, None).unwrap();
        c.advance(86_400);
        c.compound().unwrap();
    }
    let total: u128 = (0..4).map(|v| delegated(&c, v)).sum();
    assert!(
        delegated(&c, 0) * 100 < total * 20,
        "v0 drifted under its 25%: {} of {total}",
        delegated(&c, 0)
    );
    assert!(!c.state().imbalance_budget.is_zero());

    let res = c.mint(&cycler, 10_000 * ATOM, None).unwrap();
    let paid = attr(&res, "imbalance_fee").parse::<u128>().unwrap();
    assert!(paid > 0);
    assert_eq!(attr(&res, "imbalance_rebate"), "0");

    c.advance(86_400);
    c.compound().unwrap();
    let held = c.lst(&cycler);

    // The control: v0 under the maximum, seen there by a Compound, and the hold over, the same
    // burn is paid a rebate.
    let saved = c.snapshot();

    c.set_commission(0, 500);
    c.compound().unwrap();
    c.advance(3_600);
    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(held),
        max_legs: None,
        split: None,
    });
    assert!(!quote.imbalance_rebate.is_zero(), "{quote:?}");

    c.restore(saved);

    assert!(c.state().rebates_paused);

    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(held),
        max_legs: None,
        split: None,
    });
    assert!(quote.imbalance_rebate.is_zero(), "{quote:?}");

    let res = c.burn(&cycler, held, None).unwrap();
    assert_eq!(attr(&res, "imbalance_rebate"), "0");
    c.check_invariants();
}

#[test]
fn pinned_mints_and_deposits_onto_it_are_still_refused() {
    let mut c = chain();
    let alice = c.addr("alice");
    assert_eq!(
        c.mint(&alice, 10 * ATOM, Some(0)).unwrap_err(),
        not_mintable(0)
    );
    assert_eq!(
        deposit(&mut c, &alice, 0, 10 * ATOM).unwrap_err(),
        not_mintable(0)
    );

    let sim = c.try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
        amount: Uint128::new(ATOM),
        validator: Some(val(0)),
        max_legs: None,
    });
    assert!(sim.unwrap_err().contains(&not_mintable(0)));

    let sim = c.try_q::<MintSimulation>(QueryMsg::SimulateDeposit {
        shares: vec![Allocation {
            validator: val(0),
            amount: Uint128::new(ATOM),
        }],
    });
    assert!(sim.unwrap_err().contains(&not_mintable(0)));
}

/// Every weighted validator above the maximum: a default mint is refused with its own error;
/// Compound still claims and charges the fee, and leaves the rewards idle (in the holders' value)
/// until a validator can take them.
#[test]
fn every_validator_above_the_maximum() {
    let mut c = chain();

    for v in 1..4 {
        c.set_commission(v, HIGH);
    }
    let alice = c.addr("alice");
    let refused = "no basket validator can take new stake (each is out of the bonded set or above the commission maximum): the admin must set a new basket";
    assert_eq!(c.mint(&alice, 10 * ATOM, None).unwrap_err(), refused);

    let sim = c.try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
        amount: Uint128::new(ATOM),
        validator: None,
        max_legs: None,
    });
    assert!(sim.unwrap_err().contains(refused));
    assert_eq!(
        c.bal(&alice, BOND),
        10 * ATOM,
        "the refused mint reverted whole"
    );

    let before: Vec<u128> = (0..4).map(|v| delegated(&c, v)).collect();

    c.advance(86_400);
    let r0 = c.rate();
    let res = c.compound().unwrap();
    assert_ne!(attr(&res, "rewards"), "0");
    assert_ne!(attr(&res, "fee_minted"), "0");
    assert_eq!(attr(&res, "delegated"), "0");
    assert_eq!((0..4).map(|v| delegated(&c, v)).collect::<Vec<_>>(), before);

    let idle = c.state().idle;
    assert!(idle.u128() > 0);
    assert!(c.rate() >= r0);

    // A second Compound charges no fee again on what stayed idle.
    let res = c.compound().unwrap();
    assert_eq!(attr(&res, "fee"), "0");
    c.check_invariants();

    // One validator back under the maximum: the next Compound delegates the idle to it.
    c.set_commission(2, 500);
    let res = c.compound().unwrap();
    assert!(attr(&res, "delegated").parse::<u128>().unwrap() >= idle.u128() - 4);
    assert!(delegated(&c, 2) > before[2]);
    assert_eq!(delegated(&c, 1), before[1]);

    c.mint(&alice, 10 * ATOM, None).unwrap();

    c.check_invariants();
}

fn now(c: &Chain) -> u64 {
    c.env().block.time.seconds()
}

fn seen_at(c: &Chain, v: usize) -> Option<u64> {
    let b: BasketResponse = c.q(QueryMsg::Basket {});

    b.validators
        .iter()
        .find(|x| x.validator == val(v))
        .and_then(|x| x.above_max_seen_at)
        .map(|t| t.seconds())
}

fn validator_hold(c: &Chain, v: usize) -> Option<u64> {
    let b: BasketResponse = c.q(QueryMsg::Basket {});

    b.validators
        .iter()
        .find(|x| x.validator == val(v))
        .and_then(|x| x.hold_until)
        .map(|t| t.seconds())
}

fn hold_until(c: &Chain) -> Option<u64> {
    c.state().commission_hold_until.map(|t| t.seconds())
}

fn hold_open(c: &Chain) -> bool {
    c.state().commission_hold_open
}

/// The hold: each Compound that sees a weighted validator above the
/// maximum records it and the hold is open; back under the maximum, rebates stay off until a
/// Compound has seen it there, and for the cooldown after that one, in every pricing, in `State`
/// and in `ReportJailed`'s attribute; then they are on.
#[test]
fn rebates_stay_off_for_the_cooldown_after_the_first_compound_under_the_maximum() {
    let mut c = chain();
    let alice = c.addr("alice");

    // A pinned mint onto v1 fills the pool; v3 is under-weight: a pinned mint onto it is rebated
    // when rebates are on.
    c.mint(&alice, 300 * ATOM, Some(1)).unwrap();

    assert_eq!(seen_at(&c, 0), None);
    assert_eq!((hold_until(&c), hold_open(&c)), (None, false));

    let res = c.compound().unwrap();
    assert_eq!(attr(&res, "above_max_commission"), val(0));
    assert_eq!(seen_at(&c, 0), Some(now(&c)));

    c.advance(1_800);
    c.compound().unwrap();
    let last = now(&c);
    assert_eq!(seen_at(&c, 0), Some(last));
    assert_eq!((hold_until(&c), hold_open(&c)), (None, true));

    // v0 lowers its commission: the hold stays open, however long no Compound runs.
    c.set_commission(0, 500);
    c.advance(10 * 3_600);

    assert!(c.state().rebates_paused);
    assert!(hold_open(&c));

    let res = c.mint(&alice, 10 * ATOM, Some(3)).unwrap();
    assert_eq!(
        attr(&res, "imbalance_rebate"),
        "0",
        "a pinned mint with the hold open"
    );

    // The first Compound that sees it under starts the cooldown and closes the sighting.
    let res = c.compound().unwrap();
    assert!(res
        .attributes
        .iter()
        .all(|a| a.key != "above_max_commission"));
    assert_eq!(attr(&res, "commission_hold_started"), val(0));

    let last = now(&c);
    assert_eq!(
        (seen_at(&c, 0), validator_hold(&c, 0)),
        (None, Some(last + 3_600))
    );
    assert_eq!((hold_until(&c), hold_open(&c)), (Some(last + 3_600), false));

    // A later Compound changes nothing.
    c.advance(60);

    assert!(c
        .compound()
        .unwrap()
        .attributes
        .iter()
        .all(|a| a.key != "commission_hold_started"));
    assert_eq!(validator_hold(&c, 0), Some(last + 3_600));

    c.advance(3_599 - 60);

    assert!(c.state().rebates_paused);
    assert!(
        c.state().rebates_paused_until.seconds() < now(&c),
        "not the basket cooldown"
    );

    let res = c.mint(&alice, 10 * ATOM, Some(3)).unwrap();
    assert_eq!(
        attr(&res, "imbalance_rebate"),
        "0",
        "a pinned mint during the hold"
    );

    let sim: MintSimulation = c.q(QueryMsg::SimulateMintNative {
        amount: Uint128::new(10 * ATOM),
        validator: Some(val(3)),
        max_legs: None,
    });
    assert!(sim.imbalance_rebate.is_zero());

    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(10 * ATOM),
        max_legs: None,
        split: Some(one_leg(1)),
    });
    assert!(quote.imbalance_rebate.is_zero());

    // `ReportJailed`'s attribute agrees: v2 recorded out, back in the set.
    c.set_bonded(2, false);
    c.exec(&alice, &[], ExecuteMsg::ReportJailed { validator: val(2) })
        .unwrap();
    c.set_bonded(2, true);
    let res = c
        .exec(&alice, &[], ExecuteMsg::ReportJailed { validator: val(2) })
        .unwrap();
    assert_eq!(attr(&res, "rebates_paused"), "true");

    // The hold's end: on again, and `State` shows no past end.
    c.advance(1);

    assert_eq!(now(&c), last + 3_600);
    assert!(!c.state().rebates_paused);
    assert_eq!((hold_until(&c), hold_open(&c)), (None, false));
    assert_eq!(validator_hold(&c, 0), Some(last + 3_600));

    let res = c
        .exec(&alice, &[], ExecuteMsg::ReportJailed { validator: val(2) })
        .unwrap();
    assert_eq!(attr(&res, "rebates_paused"), "false");

    let res = c.mint(&alice, 10 * ATOM, Some(3)).unwrap();
    assert_ne!(
        attr(&res, "imbalance_rebate"),
        "0",
        "a pinned mint after the hold"
    );
    c.check_invariants();
}

/// Ten days of the others' default mints and daily Compounds with v0 above the maximum: v0 is
/// left under its weight. Once v0 is back under the maximum, the first default mint
/// fills v0's gap and is paid no rebate during the hold; the pool keeps what the others paid.
#[test]
fn the_gap_a_breach_left_is_not_paid_out_during_the_hold() {
    let mut c = chain();
    let (others, filler) = (c.addr("others"), c.addr("filler"));

    for _ in 0..10 {
        c.mint(&others, 2_000 * ATOM, None).unwrap();
        c.advance(86_400);
        c.compound().unwrap();
    }
    let pool = c.state().imbalance_budget;
    assert!(!pool.is_zero());

    c.set_commission(0, 500);
    let before = delegated(&c, 0);
    let res = c.mint(&filler, 10_000 * ATOM, None).unwrap();
    assert!(delegated(&c, 0) > before, "the mint fills v0");
    assert_eq!(attr(&res, "imbalance_rebate"), "0");
    assert!(c.state().imbalance_budget >= pool);

    // The control: a Compound saw it under, the hold over, the same mint is rebated (the
    // Compound fills part of the gap).
    let mut d = chain();

    for _ in 0..10 {
        d.mint(&others, 2_000 * ATOM, None).unwrap();
        d.advance(86_400);
        d.compound().unwrap();
    }
    d.set_commission(0, 500);
    d.compound().unwrap();
    d.advance(3_600);
    let res = d.mint(&filler, 10_000 * ATOM, None).unwrap();
    assert_ne!(attr(&res, "imbalance_rebate"), "0");
    c.check_invariants();
}

/// The operator of v0 toggles its commission around the maximum, round after
/// round (above it for ten days of the others' default mints and Compounds, under it, then a
/// 20,000 ATOM default mint and a default-plan burn of it at once): during the hold neither is
/// rebated, and the pool never pays out.
#[test]
fn toggling_the_commission_collects_nothing() {
    let mut c = chain();
    let (others, operator) = (c.addr("others"), c.addr("operator"));

    for round in 0..3 {
        c.set_commission(0, HIGH);
        for _ in 0..10 {
            c.mint(&others, 1_000 * ATOM, None).unwrap();
            c.advance(86_400);
            c.compound().unwrap();
        }
        c.set_commission(0, 500);
        let pool = c.state().imbalance_budget;
        let res = c.mint(&operator, 20_000 * ATOM, None).unwrap();
        assert_eq!(
            attr(&res, "imbalance_rebate"),
            "0",
            "round {round}: the mint"
        );

        let held = c.lst(&operator);
        let res = c.burn(&operator, held, None).unwrap();
        assert_eq!(
            attr(&res, "imbalance_rebate"),
            "0",
            "round {round}: the burn"
        );
        assert!(
            c.state().imbalance_budget >= pool,
            "round {round}: the pool paid out"
        );

        c.advance(3_600);

        c.check_invariants();
    }
}

/// `SetBasket` removing a validator clears its hold (the basket change's cooldown applies); one
/// kept in the basket keeps its own. A jail removal clears it too.
#[test]
fn a_removal_clears_the_hold() {
    let mut c = chain();

    c.set_commission(1, HIGH);
    c.compound().unwrap();
    let t = now(&c);
    assert_eq!((seen_at(&c, 0), seen_at(&c, 1)), (Some(t), Some(t)));

    c.advance(600);
    // v1 back under the maximum and kept; v0 removed.
    c.set_commission(1, 500);
    let basket = vec![
        BasketEntry {
            validator: val(1),
            weight_bps: 3_334,
        },
        BasketEntry {
            validator: val(2),
            weight_bps: 3_333,
        },
        BasketEntry {
            validator: val(3),
            weight_bps: 3_333,
        },
    ];

    c.admin(ExecuteMsg::SetBasket {
        basket: basket.clone(),
    })
    .unwrap();

    assert_eq!(seen_at(&c, 0), None);
    assert_eq!(seen_at(&c, 1), Some(t));
    assert!(hold_open(&c), "v1 kept: its hold stays open");
    assert_eq!(c.state().rebates_paused_until.seconds(), t + 600 + 3_600);

    // The basket's cooldown over, the kept validator's hold is still open, until a Compound sees
    // it under and the cooldown after it.
    c.advance(3_601);

    assert!(c.state().rebates_paused);

    c.compound().unwrap();
    let u = now(&c);
    assert_eq!(
        (seen_at(&c, 1), validator_hold(&c, 1)),
        (None, Some(u + 3_600))
    );
    assert_eq!(hold_until(&c), Some(u + 3_600));
    assert!(c.state().rebates_paused);

    // Kept, then removed by a later basket: cleared.
    c.advance(600);
    let mut without_v1 = basket.clone();

    without_v1.remove(0);
    without_v1[0].weight_bps = 5_000;
    without_v1[1].weight_bps = 5_000;
    c.admin(ExecuteMsg::SetBasket { basket: without_v1 })
        .unwrap();

    assert_eq!((seen_at(&c, 1), validator_hold(&c, 1)), (None, None));
    assert_eq!((hold_until(&c), hold_open(&c)), (None, false));

    // A jail removal: v2 above the maximum, seen by a Compound, then out of the set until removed.
    let anyone = c.addr("anyone");

    c.advance(3_601);
    c.set_commission(2, HIGH);
    c.compound().unwrap();

    assert!(seen_at(&c, 2).is_some());

    c.set_bonded(2, false);
    let mut removed = false;

    for _ in 0..40 {
        let res = c
            .exec(&anyone, &[], ExecuteMsg::ReportJailed { validator: val(2) })
            .unwrap();

        if attr(&res, "stage") == "removed" {
            removed = true;
            break;
        }
        c.advance(6 * 3_600);
    }

    assert!(removed);
    assert_eq!((seen_at(&c, 2), validator_hold(&c, 2)), (None, None));
    assert_eq!((hold_until(&c), hold_open(&c)), (None, false));
    c.check_invariants();
}

/// A jail removal clears a running hold too (its end stored, the sighting closed).
#[test]
fn a_jail_removal_clears_a_running_hold() {
    let mut c = chain();
    let anyone = c.addr("anyone");

    c.compound().unwrap();
    c.set_commission(0, 500);
    c.compound().unwrap();

    assert!(validator_hold(&c, 0).is_some());

    c.set_bonded(0, false);
    let mut removed = false;

    for _ in 0..40 {
        let res = c
            .exec(&anyone, &[], ExecuteMsg::ReportJailed { validator: val(0) })
            .unwrap();

        if attr(&res, "stage") == "removed" {
            removed = true;
            break;
        }
        c.advance(6 * 3_600);
    }

    assert!(removed);
    assert_eq!((seen_at(&c, 0), validator_hold(&c, 0)), (None, None));
    assert_eq!((hold_until(&c), hold_open(&c)), (None, false));
    c.check_invariants();
}

const WEEK: u64 = 7 * 86_400;

/// A 7-day cooldown, then 30 days of breach (v0 above the maximum)
/// with the others' daily default mints and Compounds: v0 is left under its weight, the pool
/// holds the others' penalties.
fn long_breach() -> Chain {
    let mut c = chain();

    c.set_params(|p| p.rebate_cooldown_s = WEEK);
    let others = c.addr("others");

    for _ in 0..30 {
        c.mint(&others, 1_000 * ATOM, None).unwrap();
        c.advance(86_400);
        c.compound().unwrap();
    }

    assert!(hold_open(&c));

    c
}

/// After the lowering, with no Compound since: the hold is still open, the first default mint
/// fills v0 and is paid no rebate; the cooldown starts at the next Compound and rebates come back
/// at its end.
fn no_rebate_until_a_compound_and_the_cooldown(c: &mut Chain) {
    let filler = c.addr("filler");
    let pool = c.state().imbalance_budget;
    assert!(!pool.is_zero());
    assert!(c.state().rebates_paused && hold_open(c));

    let sim: MintSimulation = c.q(QueryMsg::SimulateMintNative {
        amount: Uint128::new(10_000 * ATOM),
        validator: None,
        max_legs: None,
    });
    assert!(sim.imbalance_rebate.is_zero());

    let before = delegated(c, 0);
    let res = c.mint(&filler, 10_000 * ATOM, None).unwrap();
    assert!(delegated(c, 0) > before, "the mint fills v0");
    assert_eq!(attr(&res, "imbalance_rebate"), "0");
    assert!(c.state().imbalance_budget >= pool, "the pool paid out");

    c.compound().unwrap();
    let t = now(c);
    assert_eq!((hold_until(c), hold_open(c)), (Some(t + WEEK), false));

    c.advance(WEEK - 1);

    assert!(c.state().rebates_paused);

    c.advance(1);

    assert!(!c.state().rebates_paused);
    c.check_invariants();
}

/// After the breach, the reporter stops for 8 days (longer than the cooldown) while
/// the others' mints go on, and v0 lowers its commission on the last day: no rebate.
#[test]
fn a_bot_outage_does_not_end_the_hold() {
    let mut c = long_breach();
    let others = c.addr("others");

    for d in 0..8 {
        c.mint(&others, 1_000 * ATOM, None).unwrap();
        c.advance(86_400);
        if d == 6 {
            c.set_commission(0, 500);
        }
    }
    no_rebate_until_a_compound_and_the_cooldown(&mut c);
}

/// After the breach, the admin pauses for 8 days, v0 lowers its commission during
/// the pause, the admin unpauses: no rebate.
#[test]
fn an_admin_pause_does_not_end_the_hold() {
    let mut c = long_breach();

    c.admin(ExecuteMsg::Pause {}).unwrap();
    c.advance(4 * 86_400);
    c.set_commission(0, 500);
    c.advance(4 * 86_400);
    c.admin(ExecuteMsg::Unpause {}).unwrap();
    no_rebate_until_a_compound_and_the_cooldown(&mut c);
}
