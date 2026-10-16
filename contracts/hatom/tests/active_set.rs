//! The active set as the contract reads it (`hatom::active_set`): on a chain that serves the
//! staking module's gRPC `Query/Validator` (the Hub) each reader asks about its own validators and
//! never reads the whole set; a chain that comes to refuse the query costs one refused query and
//! the set, and nothing fails. The two give the same contract, operation for operation.

mod common;

use common::*;
use cosmwasm_std::{Coin, Uint128};
use hatom::msg::{
    Allocation, BasketEntry, BurnSimulation, ExecuteMsg, MintSimulation, QueryMsg, RateResponse,
    StateResponse,
};

const W: [u32; 3] = [5_000, 3_000, 2_000];

/// A contract of three validators on a chain of five (created while the chain served the query),
/// then refusing it or not.
fn chain(refused: bool) -> Chain {
    let c = Chain::new(5, &W);

    c.st.borrow_mut().validator_query_refused = refused;
    c
}

/// The chain's queries since the last call: (of one validator, refused, of the whole set).
fn asked(c: &Chain) -> (u32, u32, u32) {
    let s = c.st.borrow();

    (
        s.validator_queries.take(),
        s.refused_queries.take(),
        s.set_queries.take(),
    )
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

fn entry(v: usize, weight_bps: u32) -> BasketEntry {
    BasketEntry {
        validator: val(v),
        weight_bps,
    }
}

/// Every reader of the active set, and what it asks the chain: `per(n)` for a reading about `n`
/// validators.
fn readers(c: &mut Chain, per: &dyn Fn(u32) -> (u32, u32, u32)) {
    let (alice, bot) = (c.addr("alice"), c.addr("bot"));
    let none = (0, 0, 0);
    assert_eq!(
        asked(c),
        (3, 0, 0),
        "the creation's basket: its three validators"
    );

    c.mint(&alice, 10_000 * ATOM, None).unwrap();

    assert_eq!(asked(c), per(3), "a mint");

    c.mint(&alice, 100 * ATOM, Some(2)).unwrap();

    assert_eq!(asked(c), per(3), "a pinned mint");

    deposit(c, &alice, 1, 100 * ATOM).unwrap();

    assert_eq!(asked(c), per(3), "an LSM deposit");

    c.advance(12_600);
    c.compound().unwrap();

    assert_eq!(asked(c), per(3), "a Compound");

    // The queries: `State` for the rebate pause, never `Rate`.
    let _: RateResponse = c.q(QueryMsg::Rate {});
    assert_eq!(asked(c), none, "Rate");

    let _: StateResponse = c.state();
    assert_eq!(asked(c), per(3), "State");

    let _: MintSimulation = c.q(QueryMsg::SimulateMintNative {
        amount: Uint128::new(ATOM),
        validator: None,
        max_legs: None,
    });
    assert_eq!(asked(c), per(3), "the mint simulation");

    let _: MintSimulation = c.q(QueryMsg::SimulateDeposit {
        shares: vec![Allocation {
            validator: val(1),
            amount: Uint128::new(ATOM),
        }],
    });
    assert_eq!(asked(c), per(3), "the deposit simulation");

    // A burn asks only when it would pay a rebate: the pinned mint and the deposit left v2 and v1
    // over their targets, so an exit through v0 moves away from target (no rebate at stake)…
    c.advance(100_000);
    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(10 * ATOM),
        max_legs: None,
        split: Some(one_leg(0)),
    });
    assert!(quote.imbalance_rebate.is_zero());
    assert_eq!(asked(c), none, "a burn quote with no rebate");

    c.burn(&alice, 10 * ATOM, Some(0)).unwrap();

    assert_eq!(
        asked(c),
        none,
        "a burn with no rebate: the exit reads no validator at all"
    );

    // …and one through v2 earns one: one reading decides it.
    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: Uint128::new(10 * ATOM),
        max_legs: None,
        split: Some(one_leg(2)),
    });
    assert!(!quote.imbalance_rebate.is_zero());
    assert_eq!(asked(c), per(3), "a rebated burn quote");

    let res = c.burn(&alice, 10 * ATOM, Some(2)).unwrap();
    assert_ne!(attr(&res, "imbalance_rebate"), "0");
    assert_eq!(asked(c), per(3), "a rebated burn");

    // The jail report: the reported validator, and the basket's weighted ones for the pause's
    // "any out" when it is back in the set (the whole set, read once, serves both).
    c.set_bonded(1, false);
    let res = c
        .exec(&bot, &[], ExecuteMsg::ReportJailed { validator: val(1) })
        .unwrap();
    assert_eq!(attr(&res, "stage"), "recorded");
    assert_eq!(
        asked(c),
        per(1),
        "ReportJailed, out of the set: one validator"
    );

    c.set_bonded(1, true);
    c.advance(60);
    let res = c
        .exec(&bot, &[], ExecuteMsg::ReportJailed { validator: val(1) })
        .unwrap();
    assert_eq!(attr(&res, "stage"), "probation");
    assert_eq!(
        asked(c),
        per(1 + 3),
        "ReportJailed, back in the set: it, then the basket"
    );

    // A new basket: the validators it names (v3 and v4, not the three it had).
    c.admin(ExecuteMsg::SetBasket {
        basket: vec![entry(3, 6_000), entry(4, 4_000)],
    })
    .unwrap();

    assert_eq!(
        asked(c),
        per(2),
        "SetBasket: the new basket's two validators"
    );
}

/// On the Hub: one query per validator the reader cares about, and the whole set never.
#[test]
fn each_reader_asks_about_its_own_validators() {
    readers(&mut chain(false), &|n| (n, 0, 0));
}

/// The chain took the query off its accept-list (an upgrade): every reader pays one refused query
/// and reads the set, and nothing fails: deposits, the Compound, the simulations, the exits.
#[test]
fn a_chain_that_refuses_the_query_breaks_nothing() {
    readers(&mut chain(true), &|_| (0, 1, 1));
}

/// A basket names its validators in lowercase. The chain decodes an all-uppercase bech32 address
/// to the validator of the lowercase one, and keeps a validator under the spelling it was created
/// with; but the contract's delegations and the share denoms come back in lowercase, which an
/// uppercase entry never matches. Such an entry is refused before the chain is asked anything,
/// whichever way the set is read, and so is the same validator under its two spellings: a basket
/// is never larger than the active set.
#[test]
fn a_basket_refuses_an_uppercase_spelling_before_any_query() {
    let upper = |v: usize, weight_bps| BasketEntry {
        validator: val(v).to_uppercase(),
        weight_bps,
    };

    for refused in [false, true] {
        let mut c = chain(refused);
        let before = books(&c);

        asked(&c);
        for basket in [
            vec![entry(4, 4_000), upper(3, 6_000)],
            vec![upper(3, 10_000)],
            vec![entry(3, 5_000), upper(3, 5_000)],
            vec![upper(3, 5_000), entry(3, 5_000)],
        ] {
            let err = c.admin(ExecuteMsg::SetBasket { basket }).unwrap_err();
            assert_eq!(
                err,
                format!("invalid basket: bad entry {}", val(3).to_uppercase()),
                "refused {refused}"
            );
            assert_eq!(asked(&c), (0, 0, 0), "refused {refused}");
        }
        // One uppercase letter is enough (the chain refuses mixed case; the contract does not ask).
        let mixed = val(3).replacen('v', "V", 1);
        let err = c
            .admin(ExecuteMsg::SetBasket {
                basket: vec![BasketEntry {
                    validator: mixed.clone(),
                    weight_bps: 10_000,
                }],
            })
            .unwrap_err();
        assert_eq!(
            (err, asked(&c)),
            (format!("invalid basket: bad entry {mixed}"), (0, 0, 0))
        );
        assert_eq!(books(&c), before, "nothing changed");

        // The lowercase spelling is taken.
        c.admin(ExecuteMsg::SetBasket {
            basket: vec![entry(3, 6_000), entry(4, 4_000)],
        })
        .unwrap();

        assert_eq!(asked(&c), if refused { (0, 1, 1) } else { (2, 0, 0) });
    }
}

/// A validator the chain keeps under an uppercase address (its creator sent it so: the staking
/// module stores the string as sent) can never enter a basket: the set has it under that string
/// alone, the contract refuses the string, and the lowercase spelling is no member of the set.
#[test]
fn a_validator_stored_in_uppercase_never_enters_a_basket() {
    let one = |v: &str| ExecuteMsg::SetBasket {
        basket: vec![BasketEntry {
            validator: v.into(),
            weight_bps: 10_000,
        }],
    };

    for refused in [false, true] {
        let mut c = chain(refused);
        let stored = val(3).to_uppercase();

        {
            let mut st = c.st.borrow_mut();
            let v = st.validators.remove(&val(3)).unwrap();

            st.validators.insert(stored.clone(), v);
        }
        let before = books(&c);

        asked(&c);

        assert_eq!(
            c.admin(one(&stored)).unwrap_err(),
            format!("invalid basket: bad entry {stored}")
        );
        assert_eq!(asked(&c), (0, 0, 0));
        assert_eq!(
            c.admin(one(&val(3))).unwrap_err(),
            format!(
                "validator {} is not bonded, or above the commission maximum",
                val(3)
            )
        );
        assert_eq!(asked(&c), if refused { (0, 1, 1) } else { (1, 0, 0) });
        assert_eq!(books(&c), before, "nothing changed");
    }
}

/// What an operation left: the chain's books and the contract's storage.
fn books(c: &Chain) -> String {
    let (st, core) = c.snapshot();

    format!(
        "{:?} {:?} {:?} {:?} {core:?}",
        st.bank, st.supply, st.delegations, st.pending
    )
}

/// The same random life on two chains: the Hub's (single queries), and one that refuses the query
/// (the fallback). Every operation answers the same on the two (the response's attributes and
/// messages, or the error), every simulation and query too, and the books stay equal: validators
/// leaving and rejoining the set, deleted, above the commission maximum, reported, removed.
#[test]
fn the_two_ways_give_the_same_contract() {
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut rnd = |k: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % k
    };

    for round in 0..10 {
        let mut chains = [chain(false), chain(true)];

        for c in &mut chains {
            let alice = c.addr("alice");

            c.mint(&alice, 20_000 * ATOM, None).unwrap();
        }
        for step in 0..70 {
            let (op, v, amount, secs) = (
                rnd(12),
                rnd(5) as usize,
                (1 + rnd(900)) as u128 * ATOM,
                1 + rnd(40_000),
            );
            let flip = rnd(2) == 0;
            let bps = [0, 500, 2_000, 2_001, 10_000][rnd(5) as usize];
            let mut seen: Vec<String> = vec![];

            for c in &mut chains {
                let (alice, bot) = (c.addr("alice"), c.addr("bot"));
                let held = c.lst(&alice);
                let out = match op {
                    0 => format!("{:?}", c.mint(&alice, amount, None)),
                    1 => format!("{:?}", c.mint(&alice, amount, Some(v))),
                    2 => format!("{:?}", deposit(c, &alice, v, amount)),
                    3 => format!("{:?}", c.burn(&alice, amount.min(held / 3).max(1), None)),
                    4 => format!("{:?}", c.burn(&alice, amount.min(held / 3).max(1), Some(v))),
                    5 => {
                        c.advance(secs);
                        format!("{:?}", c.compound())
                    }
                    6 | 7 => {
                        if let Some(x) = c.st.borrow_mut().validators.get_mut(&val(v)) {
                            match op {
                                6 => x.bonded = flip,
                                _ => x.commission_bps = bps,
                            }
                        }
                        String::new()
                    }
                    // The chain deletes a validator's record (unbonded with no delegator left).
                    8 if flip => {
                        c.st.borrow_mut().validators.remove(&val(v));
                        String::new()
                    }
                    8 => {
                        c.st.borrow_mut().validators.insert(
                            val(v),
                            Val {
                                bonded: true,
                                commission_bps: 500,
                            },
                        );
                        String::new()
                    }
                    9 => {
                        c.advance(secs);
                        format!(
                            "{:?}",
                            c.exec(&bot, &[], ExecuteMsg::ReportJailed { validator: val(v) })
                        )
                    }
                    10 => {
                        let basket = if flip {
                            vec![entry(v, 7_000), entry((v + 1) % 5, 3_000)]
                        } else {
                            basket(&W)
                        };

                        format!("{:?}", c.admin(ExecuteMsg::SetBasket { basket }))
                    }
                    _ => String::new(),
                };
                // Every query and simulation that reads the active set, after every operation.
                let amount = Uint128::new(amount);
                let quotes = format!(
                    "{:?} {:?} {:?} {:?} {:?} {:?}",
                    c.try_q::<StateResponse>(QueryMsg::State {}),
                    c.try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
                        amount,
                        validator: None,
                        max_legs: None
                    }),
                    c.try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
                        amount,
                        validator: Some(val(v)),
                        max_legs: Some(2)
                    }),
                    c.try_q::<MintSimulation>(QueryMsg::SimulateDeposit {
                        shares: vec![Allocation {
                            validator: val(v),
                            amount
                        }]
                    }),
                    c.try_q::<BurnSimulation>(QueryMsg::SimulateBurn {
                        amount,
                        max_legs: None,
                        split: None
                    }),
                    c.try_q::<BurnSimulation>(QueryMsg::SimulateBurn {
                        amount,
                        max_legs: None,
                        split: Some(one_leg(v))
                    }),
                );

                seen.push(format!("{out}\n{quotes}\n{}", books(c)));
            }

            assert_eq!(
                seen[0], seen[1],
                "round {round} step {step} op {op}: the single queries against the fallback"
            );
        }
        // Each chain asked its own way throughout (the creations asked about three validators).
        let counts: Vec<_> = chains.iter().map(asked).collect();
        assert!(
            counts[0].0 > 500 && counts[0].1 == 0 && counts[0].2 == 0,
            "round {round}: {counts:?}"
        );
        assert!(
            counts[1].0 == 3 && counts[1].1 == counts[1].2 && counts[1].2 > 200,
            "round {round}: {counts:?}"
        );
    }
}
