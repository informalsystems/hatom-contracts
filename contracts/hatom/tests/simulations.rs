//! The simulations against the execution: they are the execution's own pricing over the same
//! snapshot, so on random states a quote equals what the operation then does in the same block,
//! to the unit, and fails where it fails.

mod common;

use common::*;
use cosmwasm_std::{Coin, Uint128};
use hatom::msg::{Allocation, BurnSimulation, ExecuteMsg, MintSimulation, QueryMsg};

struct Rng(u64);
impl Rng {
    fn next(&mut self, k: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % k.max(1)
    }
}

fn minted(res: &cosmwasm_std::Response) -> u128 {
    attr(res, "minted").parse().unwrap()
}

#[test]
fn quotes_equal_execution_on_random_states() {
    for seed in 1..=12u64 {
        let mut r = Rng((seed * 7919) | 1);
        let n = 2 + r.next(4) as usize;
        let mut w: Vec<u32> = (0..n).map(|_| 1 + r.next(100) as u32).collect();
        let sum: u32 = w.iter().sum();

        w.iter_mut().for_each(|x| *x = *x * 10_000 / sum);
        w[0] += 10_000 - w.iter().sum::<u32>();
        let mut c = Chain::with(n + 1, |m| {
            m.basket = basket(&w);
            m.params.imbalance.max_fee_bps = 2_000;
            m.params.rebate_cooldown_s = 60;
            m.params.release_floor_s = 3_600;
        });
        let users: Vec<_> = (0..3).map(|i| c.addr(&format!("user{i}"))).collect();

        for u in &users {
            c.mint(u, (1_000 + r.next(20_000) as u128) * ATOM, None)
                .unwrap();
        }
        let (mut mints, mut burns, mut deposits) = (0, 0, 0);

        for step in 0..200 {
            let u = users[r.next(3) as usize].clone();

            match r.next(9) {
                0 | 1 => c.advance(1 + r.next(2_000)),
                2 | 3 => {
                    let amount = (1 + r.next(3_000) as u128) * ATOM;
                    let v = (r.next(2) == 0).then(|| r.next(n as u64) as usize);
                    let legs = (r.next(3) == 0).then(|| 1 + r.next(n as u64) as u32);
                    let q = c.try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
                        amount: Uint128::new(amount),
                        validator: v.map(val),
                        max_legs: legs,
                    });

                    c.give(&u, BOND, amount);
                    let x = c.exec(
                        &u,
                        &[Coin::new(amount, BOND)],
                        ExecuteMsg::MintFromNative {
                            validator: v.map(val),
                            recipient: None,
                            max_legs: legs,
                            min_out: None,
                        },
                    );

                    match (q, x) {
                        (Ok(q), Ok(x)) => {
                            assert_eq!(
                                q.minted.u128(),
                                minted(&x),
                                "seed {seed} step {step}: mint quote"
                            );

                            mints += 1;
                        }
                        (Err(_), Err(_)) => {}
                        (q, x) => panic!(
                            "seed {seed} step {step}: quote {q:?} vs execution {:?}",
                            x.map(|_| ())
                        ),
                    }
                }
                4 | 5 => {
                    let held = c.lst(&u);

                    if held == 0 {
                        continue;
                    }
                    let amount = 1 + r.next((held / 3).max(1) as u64) as u128;
                    let v = (r.next(3) == 0).then(|| r.next(n as u64) as usize);
                    let q = c.try_q::<BurnSimulation>(QueryMsg::SimulateBurn {
                        amount: Uint128::new(amount),
                        max_legs: None,
                        split: v.map(one_leg),
                    });
                    let x = c.burn(&u, amount, v);

                    match (q, x) {
                        (Ok(q), Ok(x)) => {
                            assert_eq!(
                                q.out.to_string(),
                                attr(&x, "out"),
                                "seed {seed} step {step}: burn quote"
                            );
                            assert_eq!(
                                q.imbalance_rebate.to_string(),
                                attr(&x, "imbalance_rebate")
                            );

                            burns += 1;
                        }
                        (Err(_), Err(_)) => {}
                        (q, x) => panic!(
                            "seed {seed} step {step}: quote {q:?} vs execution {:?}",
                            x.map(|_| ())
                        ),
                    }
                }
                6 => {
                    // A multi-share LSM deposit.
                    let k = 1 + r.next(n as u64) as usize;
                    let shares: Vec<Allocation> = (0..k)
                        .map(|i| Allocation {
                            validator: val((i + r.next(n as u64) as usize) % n),
                            amount: Uint128::new((1 + r.next(500) as u128) * ATOM),
                        })
                        .collect();
                    let mut seen = std::collections::BTreeSet::new();
                    let shares: Vec<Allocation> = shares
                        .into_iter()
                        .filter(|s| seen.insert(s.validator.clone()))
                        .collect();
                    let q = c.try_q::<MintSimulation>(QueryMsg::SimulateDeposit {
                        shares: shares.clone(),
                    });
                    let funds: Vec<Coin> = shares
                        .iter()
                        .enumerate()
                        .map(|(i, s)| {
                            let d = format!("{}/{}", s.validator, 10_000 + step * 10 + i);

                            c.give(&u, &d, s.amount.u128());
                            Coin::new(s.amount, d)
                        })
                        .collect();
                    let before = c.lst(&u);
                    let x = c.exec(
                        &u,
                        &funds,
                        ExecuteMsg::MintFromLsm {
                            recipient: None,
                            min_out: None,
                        },
                    );

                    match (q, x) {
                        (Ok(q), Ok(_)) => {
                            assert_eq!(
                                q.minted.u128(),
                                c.lst(&u) - before,
                                "seed {seed} step {step}: deposit quote"
                            );

                            deposits += 1;
                        }
                        (Err(_), Err(_)) => {}
                        (q, x) => panic!(
                            "seed {seed} step {step}: quote {q:?} vs execution {:?}",
                            x.map(|_| ())
                        ),
                    }
                }
                7 => {
                    // Mostly bonded: a validator out refuses every deposit into it.
                    let v = r.next(n as u64) as usize;

                    c.set_bonded(v, r.next(4) != 0);
                }
                _ => {
                    c.compound().unwrap();
                }
            }
        }

        assert!(
            mints > 5 && burns > 5 && deposits > 3,
            "seed {seed}: {mints} mints, {burns} burns, {deposits} deposits quoted"
        );
    }
}

/// While paused, the simulations refuse as the operations do.
#[test]
fn a_paused_contract_quotes_nothing() {
    let mut c = Chain::new(3, &[5_000, 3_000, 2_000]);
    let alice = c.addr("alice");

    c.mint(&alice, 1_000 * ATOM, None).unwrap();
    c.admin(ExecuteMsg::Pause {}).unwrap();
    let amount = Uint128::new(ATOM);
    assert_eq!(
        c.try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
            amount,
            validator: None,
            max_legs: None
        })
        .unwrap_err(),
        "Generic error: the contract is paused"
    );
    assert_eq!(
        c.try_q::<MintSimulation>(QueryMsg::SimulateDeposit {
            shares: vec![Allocation {
                validator: val(0),
                amount
            }]
        })
        .unwrap_err(),
        "Generic error: the contract is paused"
    );
    assert_eq!(
        c.try_q::<BurnSimulation>(QueryMsg::SimulateBurn {
            amount,
            max_legs: None,
            split: None
        })
        .unwrap_err(),
        "Generic error: the contract is paused"
    );
}
