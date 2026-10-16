//! Random chains (jails and rebonds, commissions raised above the maximum and lowered under it,
//! slashes, reward-rate drift) and random operations (default and pinned mints, burns, Compounds,
//! basket and fee changes, donations, time). At every step:
//! - no true-up is negative (`estimate_shortfall_uncovered` stays 0);
//! - rebates are off while a weighted validator is out of the bonded set or above the commission
//!   maximum, and during the commission hold: from a Compound that saw a weighted validator above
//!   the maximum until the cooldown after the first Compound that sees it back under, kept in a
//!   model beside the contract (cleared by a removal), against `Basket`, `State`'s hold fields,
//!   `State.rebates_paused` and `ReportJailed`'s attribute;
//! - and, apart from that model: once a validator a Compound saw above the maximum
//!   goes back under it, rebates stay off until a Compound has seen it under and the cooldown
//!   after that one has passed;
//! - the rate never decreases, except across a slash (a fee change included);
//! - the supply matches the books and the dead shares stay; in the end everyone exits.

mod common;

use common::*;
use std::collections::BTreeMap;

use cosmwasm_std::{Coin, Decimal256};
use hatom::msg::{BasketEntry, BasketResponse, ExecuteMsg, QueryMsg};

struct Rng(u64);
impl Rng {
    fn next(&mut self, k: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % k.max(1)
    }
}

fn uncovered(res: &cosmwasm_std::Response) -> u128 {
    res.attributes
        .iter()
        .find(|a| a.key == "estimate_shortfall_uncovered")
        .map_or(0, |a| a.value.parse().unwrap())
}

/// The mocked chain's commission maximum (`common::params`: 20%).
const MAX_BPS: u32 = 2_000;

/// Whether a weighted validator can take no new stake: out of the bonded set or above the maximum.
fn weighted_unmintable(c: &Chain) -> bool {
    let b: BasketResponse = c.q(QueryMsg::Basket {});
    let st = c.st.borrow();

    b.validators.iter().filter(|v| v.weight_bps > 0).any(|v| {
        let x = &st.validators[&v.validator];

        !x.bonded || x.commission_bps > MAX_BPS
    })
}

/// The model's hold: whether it is on now, from the weighted validators' open sightings above the
/// maximum (`seen`: the last Compound that saw each there, until one sees it under) and the hold
/// ends (`ends`: the cooldown after that Compound). Checks the contract's own record of each, and
/// `State`'s hold fields, against the model.
fn hold(
    c: &Chain,
    seen: &BTreeMap<String, u64>,
    ends: &BTreeMap<String, u64>,
    seed: u64,
    step: usize,
) -> bool {
    let b: BasketResponse = c.q(QueryMsg::Basket {});
    let now = c.env().block.time.seconds();
    let (mut open, mut until) = (false, None);

    for v in &b.validators {
        assert_eq!(
            v.above_max_seen_at.map(|t| t.seconds()),
            seen.get(&v.validator).copied(),
            "seed {seed} step {step}: {}'s sighting",
            v.validator
        );
        assert_eq!(
            v.hold_until.map(|t| t.seconds()),
            ends.get(&v.validator).copied(),
            "seed {seed} step {step}: {}'s hold end",
            v.validator
        );

        if v.weight_bps > 0 {
            open |= seen.contains_key(&v.validator);
            until = until.max(ends.get(&v.validator).copied());
        }
    }
    let s = c.state();
    assert_eq!(
        s.commission_hold_open, open,
        "seed {seed} step {step}: the hold open"
    );

    let shown = until.filter(|&t| !open && now < t);
    assert_eq!(
        s.commission_hold_until.map(|t| t.seconds()),
        shown,
        "seed {seed} step {step}: the hold's end"
    );

    open || until.is_some_and(|t| now < t)
}

/// A commission change of `v` from `before`: a validator a Compound saw above the maximum (an
/// open sighting in `seen`) going back at or under it owes a hold whose cooldown has not started
/// (`owed`: None until a Compound sees it under).
fn lowered(
    owed: &mut BTreeMap<String, Option<u64>>,
    seen: &BTreeMap<String, u64>,
    v: &str,
    before: u32,
    after: u32,
) {
    if before > MAX_BPS && after <= MAX_BPS && seen.contains_key(v) {
        owed.insert(v.to_string(), None);
    }
}

/// `common::params`' rebate cooldown.
const COOLDOWN: u64 = 3_600;

fn run(seed: u64, steps: usize) -> [u32; 8] {
    let mut r = Rng(seed | 1);
    let n = 2 + r.next(6) as usize;
    // Batches over one validator, or over all of them; a caller's fan-out of 1, 2 or 50.
    let default_legs = [1u32, n as u32][r.next(2) as usize];
    let max_legs = [default_legs, 2.max(default_legs), 50][r.next(3) as usize];
    let mut w: Vec<u32> = (0..n).map(|_| 1 + r.next(100) as u32).collect();
    let sum: u32 = w.iter().sum();

    w.iter_mut().for_each(|x| *x = *x * 10_000 / sum);
    w[0] += 10_000 - w.iter().sum::<u32>();
    let mut c = Chain::with(n + 1, |m| {
        m.basket = basket(&w);
        m.params.release_floor_s = 3_600;
        m.params.unbonding_time_s = 6 * 3_600;
        m.params.imbalance.max_fee_bps = 2_000;
        m.params.default_legs = default_legs;
        m.params.max_legs = max_legs;
    });
    let users: Vec<_> = (0..3).map(|i| c.addr(&format!("user{i}"))).collect();

    for u in &users {
        c.mint(u, (1_000 + r.next(20_000) as u128) * ATOM, None)
            .unwrap();
    }
    let anyone = c.addr("anyone");
    let mut last = c.rate();
    let mut ok = [0u32; 8];
    let mut seen: BTreeMap<String, u64> = BTreeMap::new();
    let mut ends: BTreeMap<String, u64> = BTreeMap::new();
    let mut owed: BTreeMap<String, Option<u64>> = BTreeMap::new();

    for step in 0..steps {
        let mut slashed = false;
        let u = users[r.next(3) as usize].clone();

        match r.next(16) {
            0..=2 => c.advance(1 + r.next(3_000)),
            3 => {
                let v = if r.next(2) == 0 {
                    None
                } else {
                    Some(r.next(n as u64) as usize)
                };

                ok[0] += c.mint(&u, (1 + r.next(5_000) as u128) * ATOM, v).is_ok() as u32;
            }
            4 => {
                let legs = Some(1 + r.next(n as u64) as u32);

                c.give(&u, BOND, 100 * ATOM);
                ok[0] += c
                    .exec(
                        &u,
                        &[Coin::new(100 * ATOM, BOND)],
                        ExecuteMsg::MintFromNative {
                            validator: None,
                            recipient: None,
                            max_legs: legs,
                            min_out: None,
                        },
                    )
                    .is_ok() as u32;
            }
            5 => {
                let held = c.lst(&u);

                if held > 1_000 {
                    let v = if r.next(2) == 0 {
                        None
                    } else {
                        Some(r.next(n as u64) as usize)
                    };

                    ok[1] += c.burn(&u, held / (1 + r.next(5) as u128), v).is_ok() as u32;
                }
            }
            6 | 7 => {
                if let Ok(res) = c.compound() {
                    ok[2] += 1;
                    let b: BasketResponse = c.q(QueryMsg::Basket {});
                    let now = c.env().block.time.seconds();
                    let st = c.st.borrow();

                    for v in b.validators.iter().filter(|v| v.weight_bps > 0) {
                        let x = &st.validators[&v.validator];

                        if !x.bonded {
                            continue;
                        }
                        if x.commission_bps > MAX_BPS {
                            seen.insert(v.validator.clone(), now);
                            ends.remove(&v.validator);
                        } else {
                            if seen.remove(&v.validator).is_some() {
                                ends.insert(v.validator.clone(), now + COOLDOWN);
                            }
                            if let Some(o @ None) = owed.get_mut(&v.validator) {
                                *o = Some(now + COOLDOWN);
                            }
                        }
                    }
                    ok[4] += (attr(&res, "locked") != "0") as u32;

                    assert_eq!(
                        uncovered(&res),
                        0,
                        "seed {seed} step {step}: a negative true-up at a Compound"
                    );
                }
            }
            8 => {
                // Out of the set and back, or above the commission maximum and back (to the
                // maximum itself, which is mintable, or under it).
                let v = r.next(n as u64 + 1) as usize;
                let (b, comm) = {
                    let x = &c.st.borrow().validators[&val(v)];

                    (x.bonded, x.commission_bps)
                };

                if r.next(2) == 0 {
                    c.set_bonded(v, !b);
                } else if comm > MAX_BPS {
                    let to = MAX_BPS - [0, 1 + r.next(MAX_BPS as u64) as u32][r.next(2) as usize];

                    c.set_commission(v, to);
                    lowered(&mut owed, &seen, &val(v), comm, to);
                } else {
                    c.set_commission(v, MAX_BPS + 1 + r.next(8_000) as u32);
                }
            }
            9 => {
                // Mostly small; now and then a large one (a tombstone and worse).
                let bps = if r.next(8) == 0 {
                    500 + r.next(4_500)
                } else {
                    1 + r.next(200)
                };

                c.slash(r.next(n as u64) as usize, bps as u128);
                slashed = true;
            }
            10 => {
                let v = val(r.next(n as u64) as usize);
                let to = r.next(2_500) as u32;
                let before = std::mem::replace(
                    &mut c
                        .st
                        .borrow_mut()
                        .validators
                        .get_mut(&v)
                        .unwrap()
                        .commission_bps,
                    to,
                );

                lowered(&mut owed, &seen, &v, before, to);
            }
            11 => {
                // The admin grows or shrinks the basket (refused if a validator is out of the set
                // or above the commission maximum).
                let k = 1 + r.next(n as u64 + 1) as usize;
                let w = 10_000 / k as u32;
                let basket: Vec<BasketEntry> = (0..k)
                    .map(|i| BasketEntry {
                        validator: val(i),
                        weight_bps: if i == 0 { w + 10_000 - w * k as u32 } else { w },
                    })
                    .collect();

                match c.admin(ExecuteMsg::SetBasket {
                    basket: basket.clone(),
                }) {
                    Ok(_) => {
                        let kept = |v: &String| basket.iter().any(|b| &b.validator == v);

                        seen.retain(|v, _| kept(v));
                        ends.retain(|v, _| kept(v));
                        owed.retain(|v, _| kept(v));
                    }
                    Err(e) => assert!(
                        e.contains("not bonded") || e.contains("commission"),
                        "seed {seed} step {step}: SetBasket: {e}"
                    ),
                }
            }
            12 => {
                let fee = r.next(5_001) as u32;
                let fr = c.fee_recipient.to_string();

                ok[3] += c
                    .admin(ExecuteMsg::SetFee {
                        fee_bps: fee,
                        fee_recipient: fr,
                    })
                    .is_ok() as u32;
            }
            13 => {
                // A donation to the contract.
                let me = c.me.clone();

                c.give(&me, BOND, 1 + r.next(50) as u128 * ATOM / 10);
            }
            14 => {
                let v = r.next(n as u64) as usize;

                if let Ok(res) =
                    c.exec(&anyone, &[], ExecuteMsg::ReportJailed { validator: val(v) })
                {
                    if attr(&res, "stage") == "removed" {
                        seen.remove(&val(v));
                        ends.remove(&val(v));
                        owed.remove(&val(v));
                    }
                    let paused = attr(&res, "rebates_paused") == "true";
                    assert_eq!(
                        paused,
                        c.state().rebates_paused,
                        "seed {seed} step {step}: ReportJailed's attribute"
                    );
                }
            }
            _ => {
                let rate = c.st.borrow().rate;

                c.st.borrow_mut().rate = (rate * (90 + r.next(21) as u128) / 100).max(1);
            }
        }

        c.check_invariants();

        let unmintable = weighted_unmintable(&c);

        if unmintable {
            ok[5] += 1;

            assert!(
                c.state().rebates_paused,
                "seed {seed} step {step}: a weighted validator can take no stake, rebates on"
            );
        }
        if hold(&c, &seen, &ends, seed, step) {
            ok[6] += !unmintable as u32;

            assert!(
                c.state().rebates_paused,
                "seed {seed} step {step}: during the commission hold, rebates on"
            );
        }
        let t = c.env().block.time.seconds();

        owed.retain(|_, o| o.is_none_or(|end| t < end));
        if !owed.is_empty() {
            ok[7] += 1;

            assert!(c.state().rebates_paused, "seed {seed} step {step}: back under the maximum, before a Compound saw it and the cooldown after, rebates on ({owed:?})");
        }
        let now = c.rate();

        if !slashed {
            // Rounding only: a few base units per token of supply at most.
            assert!(
                now + Decimal256::from_ratio(1u128, 1_000_000_000u128) >= last,
                "seed {seed} step {step}: rate {last} -> {now}"
            );
        }
        last = now;
    }
    // Everyone exits, once the idle is delegated (a burn is paid in delegations only): every
    // validator bonded and under the commission maximum (the walk leaves some above it), so
    // Compound has targets.
    for i in 0..=n {
        c.set_bonded(i, true);
        c.set_commission(i, 500);
    }
    c.compound().unwrap();
    for x in &users {
        let held = c.lst(x);

        if held > 0 {
            c.burn(x, held, None)
                .unwrap_or_else(|e| panic!("seed {seed}: the final exit: {e}"));
        }
    }

    c.check_invariants();

    ok
}

/// 40 seeds by default; `SEEDS=400 cargo test --release --test sim` for a longer run, `ONE=<seed>`
/// for one seed.
#[test]
fn random_operations_keep_every_invariant() {
    if let Some(seed) = std::env::var("ONE").ok().and_then(|x| x.parse().ok()) {
        run(seed, 250);
        return;
    }
    let seeds: u64 = std::env::var("SEEDS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(40);
    let mut total = [0u32; 8];

    for seed in 1..=seeds {
        let ok = run(seed * 0x9e37_79b9, 250);

        (0..8).for_each(|i| total[i] += ok[i]);
    }
    println!(
        "mints {} burns {} compounds {} fee changes {} locking compounds {} steps with a weighted validator out or above the maximum {} steps held with every weighted validator mintable {} steps owed a hold after a lowering {}",
        total[0], total[1], total[2], total[3], total[4], total[5], total[6], total[7]
    );

    assert!(total.iter().all(|&x| x > 100), "{total:?}");
}
