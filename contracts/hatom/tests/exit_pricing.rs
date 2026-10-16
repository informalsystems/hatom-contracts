//! No setting makes the contract's own pricing refuse an exit: no `Burn` is refused for its
//! imbalance penalty, whatever the params say. And the caller's split: the shares of the fair
//! payout the caller states, at the exact price, never refused for it; `min_out` is the guard, on
//! mints too.

mod common;

use common::*;
use cosmwasm_std::{Addr, Coin, Decimal, Decimal256};
use hatom::msg::{
    Allocation, BasketEntry, BurnSimulation, ExecuteMsg, MintSimulation, Params, QueryMsg,
};

/// `n` validators at equal weights, a seed deposit plus `extra` of alice's, every deposit over the
/// whole basket: balanced, as after a Compound.
fn balanced(n: usize, extra: u128) -> (Chain, Addr) {
    let mut w = vec![10_000 / n as u32; n];

    w[0] += 10_000 - w.iter().sum::<u32>();
    let mut c = Chain::new(n, &w);
    let seed = c.addr("seed");

    c.give(&seed, BOND, (200 + 50 * n as u128) * ATOM);
    c.exec(
        &seed,
        &[Coin::new((200 + 50 * n as u128) * ATOM, BOND)],
        ExecuteMsg::MintFromNative {
            validator: None,
            recipient: None,
            max_legs: Some(50),
            min_out: None,
        },
    )
    .unwrap();
    let alice = c.addr("alice");

    c.give(&alice, BOND, extra);
    c.exec(
        &alice,
        &[Coin::new(extra, BOND)],
        ExecuteMsg::MintFromNative {
            validator: None,
            recipient: None,
            max_legs: Some(50),
            min_out: None,
        },
    )
    .unwrap();
    (c, alice)
}

/// Any settings the admin could choose (a migration could), every value at an extreme of its
/// bounds or anywhere between.
fn any_params(p: &mut Params, x: u64) {
    let pick = |k: u64, lo: u64, hi: u64| match (x >> k) % 3 {
        0 => lo,
        1 => hi,
        _ => lo + x.rotate_left(k as u32) % (hi - lo).max(1),
    };

    p.max_validator_commission = Decimal::percent(pick(3, 20, 50));
    p.rebate_cooldown_s = pick(6, 0, 30 * 86_400);
    p.unbonding_time_s = pick(7, 1, 60 * 86_400);
    p.imbalance.lambda = Decimal256::percent(pick(8, 0, 1_000));
    p.imbalance.max_fee_bps = pick(9, 0, 2_000) as u32;
    p.imbalance.max_rebate_bps = pick(10, 0, 500) as u32;
    p.imbalance.budget_cap_bps = pick(11, 0, 1_000) as u32;
    p.max_legs = pick(18, 1, 50) as u32;
    p.default_legs = pick(17, 1, p.max_legs as u64) as u32;
    p.validate().unwrap();
}

/// The worst settings for an exit, spelled out: no penalty allowed, one leg, the steepest
/// imbalance curve.
fn worst(p: &mut Params, lambda_percent: u64, legs: u32) {
    p.imbalance.max_fee_bps = 0;
    p.imbalance.lambda = Decimal256::percent(lambda_percent);
    p.max_legs = legs;
    p.default_legs = legs;
}

type Setting = Box<dyn Fn(&mut Params)>;

/// The settings an exit could run under.
fn settings_all() -> Vec<Setting> {
    let mut all: Vec<Setting> = vec![];

    for lambda in [1_000, 10, 0] {
        for legs in [1, 2, 50] {
            all.push(Box::new(move |p| worst(p, lambda, legs)));
        }
    }
    for seed in 1..=24u64 {
        let x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (seed << 40) | 1;

        all.push(Box::new(move |p| any_params(p, x)));
    }
    all
}

/// The settings changed (as a migration would).
fn settings(c: &mut Chain, f: &dyn Fn(&mut Params)) {
    c.set_params(f);
}

/// On balanced baskets of 3 to 50 validators, small pools and large, a burn by the contract's own
/// plan of a tenth of the supply goes through under every setting.
#[test]
fn no_setting_refuses_an_unpinned_exit() {
    for n in [3usize, 4, 7, 16, 33, 46, 50] {
        let min = (200 + 50 * n as u128) * ATOM;

        for extra in [min / 4, 1_000_000 * ATOM] {
            let (mut c, alice) = balanced(n, extra);
            let amount = c.state().supply.u128() / 10;
            assert!(amount <= c.lst(&alice), "alice holds a tenth of the supply");

            let fresh = c.snapshot();

            for (i, set) in settings_all().iter().enumerate() {
                for max_legs in [None, Some(1), Some(50)] {
                    let what = format!("n {n}, pool {extra}, setting {i}, max_legs {max_legs:?}");

                    settings(&mut c, set.as_ref());
                    let delegated = c.state().delegated;
                    let res = c.exec(
                        &alice,
                        &[Coin::new(amount, lst_denom())],
                        ExecuteMsg::Burn {
                            recipient: None,
                            share_owner: None,
                            max_legs,
                            split: None,
                            min_out: None,
                        },
                    );
                    let res = res.unwrap_or_else(|e| panic!("{what}: a burn refused: {e}"));
                    // What left is what the burn says.
                    let out: u128 = attr(&res, "out").parse().unwrap();
                    assert_eq!(delegated.u128() - c.state().delegated.u128(), out, "{what}");
                    c.check_invariants();

                    c.restore(fresh.clone());
                }
            }
        }
    }
}

/// The plan within the limit over the fewest validators is the one taken; a holder's own
/// `max_legs` is honoured whenever its plan is within the limit. A burn
/// through one validator the holder chose is a split of one leg: its exact penalty is charged and
/// it is never refused for it; the holder's `min_out` is the guard.
#[test]
fn the_fallback_is_the_narrowest_plan_within_the_limit() {
    let (mut c, alice) = balanced(16, 1_000_000 * ATOM);
    let amount = c.state().supply.u128() / 10;
    let legs = |res: &cosmwasm_std::Response| {
        res.attributes
            .iter()
            .filter(|a| a.key == "lsm_share")
            .count()
    };
    let burn = |c: &mut Chain, max_legs| {
        c.exec(
            &alice,
            &[Coin::new(amount, lst_denom())],
            ExecuteMsg::Burn {
                recipient: None,
                share_owner: None,
                max_legs,
                split: None,
                min_out: None,
            },
        )
    };
    let fresh = c.snapshot();

    // Honest params: the asked legs, nothing widened.
    for k in [2u32, 4, 16] {
        let res = burn(&mut c, Some(k)).unwrap();
        assert_eq!(legs(&res), k as usize);
        assert!(res.attributes.iter().all(|a| a.key != "widened_to"));

        c.restore(fresh.clone());
    }
    // A limit that 4 legs pass and 2 don't: asked for 1, the burn takes 4.
    let res = burn(&mut c, Some(4)).unwrap();
    let (fee4, out4): (u128, u128) = (
        attr(&res, "imbalance_fee").parse().unwrap(),
        attr(&res, "out").parse().unwrap(),
    );

    c.restore(fresh.clone());
    let res = burn(&mut c, Some(2)).unwrap();
    let (fee2, out2): (u128, u128) = (
        attr(&res, "imbalance_fee").parse().unwrap(),
        attr(&res, "out").parse().unwrap(),
    );

    c.restore(fresh.clone());

    assert!(fee4 > 0 && fee2 > fee4);

    let bps = |fee: u128, out: u128| (fee * 10_000 / (out + fee)) as u32;
    let cap = bps(fee4, out4) + 1;
    assert!(
        bps(fee2, out2) > cap,
        "2 legs are over a limit of {cap} bps"
    );

    settings(&mut c, &|p| p.imbalance.max_fee_bps = cap);
    let res = burn(&mut c, Some(1)).unwrap();
    assert_eq!((legs(&res), attr(&res, "widened_to")), (4, "4".to_string()));
    assert_eq!(
        attr(&res, "imbalance_fee"),
        fee4.to_string(),
        "the exact penalty of the removal made"
    );

    c.restore(fresh.clone());
    // No limit passes but the whole basket: every validator, and a penalty of rounding.
    settings(&mut c, &|p| worst(p, 1_000, 1));
    let res = burn(&mut c, None).unwrap();
    assert_eq!(
        (legs(&res), attr(&res, "widened_to")),
        (16, "16".to_string())
    );
    assert!(attr(&res, "imbalance_fee").parse::<u128>().unwrap() <= 16);

    c.restore(fresh.clone());
    // A burn through one validator is the holder's choice: a split of one leg, charged its exact
    // penalty and never refused for it, under a limit of 0 too.
    settings(&mut c, &|p| worst(p, 1_000, 1));
    let pinned = |min_out: Option<u128>| burn_split(&[(3, 10_000)], min_out);
    let quote: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: (amount / 16).into(),
        max_legs: None,
        split: split(&[(3, 10_000)]),
    });
    let res = c
        .exec(&alice, &[Coin::new(amount / 16, lst_denom())], pinned(None))
        .unwrap();
    let (fee, out): (u128, u128) = (
        attr(&res, "imbalance_fee").parse().unwrap(),
        attr(&res, "out").parse().unwrap(),
    );
    assert!(
        bps(fee, out) > 500,
        "a penalty of {} bps, above the limit of an automatic plan",
        bps(fee, out)
    );
    assert_eq!(legs(&res), 1);
    assert_eq!(
        (quote.imbalance_fee.u128(), quote.out.u128()),
        (fee, out),
        "the simulation quotes the same penalty and payout"
    );
    c.check_invariants();

    c.restore(fresh.clone());
    // `min_out` is the guard: a unit above the payout refuses the burn and nothing moves; at it, it goes.
    settings(&mut c, &|p| worst(p, 1_000, 1));
    let err = c
        .exec(
            &alice,
            &[Coin::new(amount / 16, lst_denom())],
            pinned(Some(out + 1)),
        )
        .unwrap_err();
    assert_eq!(
        err,
        format!("{out} is below the minimum asked ({})", out + 1)
    );

    let res = c
        .exec(
            &alice,
            &[Coin::new(amount / 16, lst_denom())],
            pinned(Some(out)),
        )
        .unwrap();
    assert_eq!(attr(&res, "out"), out.to_string());
}

fn split(legs: &[(usize, u32)]) -> Option<Vec<BasketEntry>> {
    Some(
        legs.iter()
            .map(|&(i, weight_bps)| BasketEntry {
                validator: val(i),
                weight_bps,
            })
            .collect(),
    )
}

fn burn_split(legs: &[(usize, u32)], min_out: Option<u128>) -> ExecuteMsg {
    ExecuteMsg::Burn {
        recipient: None,
        share_owner: None,
        max_legs: None,
        split: split(legs),
        min_out: min_out.map(Into::into),
    }
}

/// (validator, amount) of each LSM share a burn paid out, in the order of the basket.
fn shares(res: &cosmwasm_std::Response) -> Vec<(String, u128)> {
    res.attributes
        .iter()
        .filter(|a| a.key == "lsm_share")
        .map(|a| {
            let coin: Coin = a.value.parse().unwrap();

            (
                coin.denom.split('/').next().unwrap().to_string(),
                coin.amount.u128(),
            )
        })
        .collect()
}

/// Who is paid a burn's shares, who owns their tokenize-share records
/// (the chain pays the shares' staking rewards to the record's owner, not to their holder), and
/// what the burn reports. The owner is `share_owner`, else the recipient, else the sender; a
/// caller that passes the shares on (a contract: the recipient) names who they end with. The
/// response's data is every leg's share, the only thing such a caller reads of a burn: a share
/// missing from it would stay with the caller for good.
#[test]
fn a_burn_reports_every_share_and_names_the_records_owner() {
    use hatom::msg::BurnResult;
    let (mut c, alice) = balanced(4, 100_000 * ATOM);
    let (relay, user) = (c.addr("relay"), c.addr("user"));
    let amount = 1_000 * ATOM;
    let fresh = c.snapshot();
    let s = |a: &Addr| Some(a.to_string());
    // (recipient, share_owner) → who holds the shares, who owns the records.
    let shapes = [
        (None, None, &alice, &alice),
        (s(&user), None, &user, &user),
        (None, s(&user), &alice, &user),
        // A contract's burn for a user: the shares to the contract, the records the user's.
        (s(&relay), s(&user), &relay, &user),
        (s(&relay), None, &relay, &relay),
    ];

    for (recipient, share_owner, holder, owner) in shapes {
        // The caller's split over three validators, then the contract's own plan over two.
        for (legs, split, max_legs) in [
            (3, split(&[(0, 2_000), (1, 3_000), (3, 5_000)]), None),
            (2, None, Some(2)),
        ] {
            let res = c
                .exec(
                    &alice,
                    &[Coin::new(amount, lst_denom())],
                    ExecuteMsg::Burn {
                        recipient: recipient.clone(),
                        share_owner: share_owner.clone(),
                        max_legs,
                        split,
                        min_out: None,
                    },
                )
                .unwrap();
            let reported: BurnResult =
                cosmwasm_std::from_json(res.data.as_ref().expect("a burn's data")).unwrap();
            let paid: Vec<Coin> = res
                .attributes
                .iter()
                .filter(|a| a.key == "lsm_share")
                .map(|a| a.value.parse().unwrap())
                .collect();
            assert_eq!(reported.shares, paid, "every leg's share, in order");
            assert_eq!(reported.shares.len(), legs);
            assert_eq!(
                reported
                    .shares
                    .iter()
                    .map(|x| x.amount.u128())
                    .sum::<u128>()
                    .to_string(),
                attr(&res, "out")
            );

            for share in &reported.shares {
                assert_eq!(
                    c.bal(holder, &share.denom),
                    share.amount.u128(),
                    "the shares are the recipient's"
                );
                assert_eq!(
                    c.st.borrow().share_owners[&share.denom],
                    owner.as_str(),
                    "the record's owner"
                );
            }

            c.check_invariants();

            c.restore(fresh.clone());
        }
    }
    // An owner that is no address: refused, nothing moves.
    let err = c
        .exec(
            &alice,
            &[Coin::new(amount, lst_denom())],
            ExecuteMsg::Burn {
                recipient: None,
                share_owner: Some("nobody".into()),
                max_legs: None,
                split: None,
                min_out: None,
            },
        )
        .unwrap_err();
    assert!(
        err.to_lowercase().contains("bech32") || err.to_lowercase().contains("address"),
        "{err}"
    );
    assert!(c.st.borrow().share_owners.is_empty());

    // A message without the field is the recipient's.
    let without_owner: ExecuteMsg =
        cosmwasm_std::from_json(br#"{"burn":{"recipient":null}}"#).unwrap();
    assert_eq!(
        without_owner,
        ExecuteMsg::Burn {
            recipient: None,
            share_owner: None,
            max_legs: None,
            split: None,
            min_out: None
        }
    );
}

/// The caller's split: the contract works out the fair payout and takes it in
/// the stated shares, floored, the remainder on the largest leg. The simulation quotes it with the same
/// code; a split of one leg at 10 000 is the burn through that validator; `max_legs` is ignored.
#[test]
fn a_split_burn_pays_the_stated_shares() {
    let (mut c, alice) = balanced(16, 1_000_000 * ATOM);
    let amount = c.state().supply.u128() / 100 + 7;
    let fresh = c.snapshot();
    let quote = |c: &Chain, legs: &[(usize, u32)]| -> BurnSimulation {
        c.q(QueryMsg::SimulateBurn {
            amount: amount.into(),
            max_legs: None,
            split: split(legs),
        })
    };

    for legs in [
        vec![(9usize, 5_500u32), (2, 4_500)],
        vec![(0, 3_333), (15, 3_333), (7, 3_334)],
        vec![(5, 9_999), (6, 1)],
        (0..16).map(|i| (i, 625)).collect(),
    ] {
        let q = quote(&c, &legs);
        let res = c
            .exec(
                &alice,
                &[Coin::new(amount, lst_denom())],
                burn_split(&legs, None),
            )
            .unwrap();
        assert_eq!(
            (
                q.value.to_string(),
                q.imbalance_fee.to_string(),
                q.imbalance_rebate.to_string(),
                q.out.to_string()
            ),
            (
                attr(&res, "value"),
                attr(&res, "imbalance_fee"),
                attr(&res, "imbalance_rebate"),
                attr(&res, "out")
            ),
            "{legs:?}"
        );
        assert!(res.attributes.iter().all(|a| a.key != "widened_to"));

        let (out, paid) = (q.out.u128(), shares(&res));
        assert_eq!(
            paid,
            q.allocation
                .iter()
                .map(|a| (a.validator.clone(), a.amount.u128()))
                .collect::<Vec<_>>(),
            "{legs:?}"
        );
        assert_eq!(
            (paid.len(), paid.iter().map(|x| x.1).sum::<u128>()),
            (legs.len(), out),
            "{legs:?}"
        );

        // Each leg its floored share; the remainder (under a unit per leg) on the largest.
        let largest = legs.iter().map(|l| l.1).max().unwrap();

        for (i, bps) in &legs {
            let got = paid.iter().find(|x| x.0 == val(*i)).unwrap().1;
            let floor = out * *bps as u128 / 10_000;
            assert!(
                got >= floor
                    && got < floor + legs.len() as u128
                    && (got == floor || legs.iter().find(|l| l.0 == *i).unwrap().1 == largest),
                "{legs:?}: leg {i} got {got} of {floor}"
            );
        }

        c.check_invariants();

        c.restore(fresh.clone());
    }

    // Taken from two validators of a balanced basket, a penalty; over the whole of it in its own
    // weights, rounding.
    assert!(quote(&c, &[(9, 5_500), (2, 4_500)]).imbalance_fee.u128() > 1_000);
    assert!(
        quote(&c, &(0..16).map(|i| (i, 625)).collect::<Vec<_>>())
            .imbalance_fee
            .u128()
            <= 16
    );

    // One leg at 10 000 is the burn through that validator, `max_legs` or not.
    let one = c
        .exec(
            &alice,
            &[Coin::new(amount, lst_denom())],
            ExecuteMsg::Burn {
                recipient: None,
                share_owner: None,
                max_legs: Some(7),
                split: split(&[(4, 10_000)]),
                min_out: None,
            },
        )
        .unwrap();

    c.restore(fresh.clone());
    let pinned = c.burn(&alice, amount, Some(4)).unwrap();
    assert_eq!(
        (attr(&one, "out"), attr(&one, "imbalance_fee"), shares(&one)),
        (
            attr(&pinned, "out"),
            attr(&pinned, "imbalance_fee"),
            shares(&pinned)
        )
    );

    c.restore(fresh.clone());
    // Out of an unbalanced basket through its over-weight validators: a rebate, as the default
    // plan would earn (the same caps).
    c.mint(&alice, 30_000 * ATOM, Some(2)).unwrap();
    c.mint(&alice, 20_000 * ATOM, Some(11)).unwrap();
    c.advance(86_400 * 30);
    let q = quote(&c, &[(2, 6_000), (11, 4_000)]);
    let res = c
        .exec(
            &alice,
            &[Coin::new(amount, lst_denom())],
            burn_split(&[(2, 6_000), (11, 4_000)], Some(q.out.u128())),
        )
        .unwrap();
    assert!(
        q.imbalance_fee.is_zero() && !q.imbalance_rebate.is_zero(),
        "{q:?}"
    );
    assert_eq!(
        (attr(&res, "out"), attr(&res, "imbalance_rebate")),
        (q.out.to_string(), q.imbalance_rebate.to_string())
    );
    c.check_invariants();
}

/// A split is priced under the rebate pauses as every exit (`plan_stage`): through the over-weight
/// validators of an unbalanced basket it earns a rebate; none while a weighted validator is out of
/// the bonded set (seen by the query a rebated exit makes), none during the cooldown after a
/// basket change. The simulation says the same each time.
#[test]
fn a_split_earns_no_rebate_under_a_pause() {
    use hatom::state::ACCOUNTING;
    let (mut c, alice) = balanced(16, 1_000_000 * ATOM);

    c.mint(&alice, 30_000 * ATOM, Some(2)).unwrap();
    c.mint(&alice, 20_000 * ATOM, Some(11)).unwrap();
    c.advance(86_400 * 30);
    let legs = [(2usize, 6_000u32), (11, 4_000)];
    let amount = 10_000 * ATOM;
    let run = |c: &mut Chain| -> (u128, u128) {
        let q: BurnSimulation = c.q(QueryMsg::SimulateBurn {
            amount: amount.into(),
            max_legs: None,
            split: split(&legs),
        });
        let fresh = c.snapshot();
        let res = c
            .exec(
                &alice,
                &[Coin::new(amount, lst_denom())],
                burn_split(&legs, None),
            )
            .unwrap();
        assert_eq!(
            (attr(&res, "imbalance_rebate"), attr(&res, "out")),
            (q.imbalance_rebate.to_string(), q.out.to_string())
        );
        c.check_invariants();

        c.restore(fresh);
        (q.imbalance_rebate.u128(), q.out.u128())
    };
    let (rebate, out) = run(&mut c);
    assert!(rebate > 0, "out of the over-weight validators: a rebate");

    // A weighted validator leaves the bonded set, unreported: no rebate, the payout less by it.
    c.set_bonded(7, false);

    assert_eq!(run(&mut c), (0, out - rebate));

    c.set_bonded(7, true);

    assert_eq!(run(&mut c), (rebate, out));

    // The cooldown after a basket change.
    let mut acc = ACCOUNTING.load(&c.deps.storage).unwrap();

    acc.rebates_paused_until = c.env().block.time.plus_seconds(600);
    ACCOUNTING.save(&mut c.deps.storage, &acc).unwrap();

    assert_eq!(run(&mut c), (0, out - rebate));

    c.advance(601);

    assert!(run(&mut c).0 > 0);
}

/// A split is checked before anything is written: 1 to 50 legs, shares of 1 bps at least summing
/// to 10 000, validators of the basket, none twice; and a validator without
/// the stake for its share refuses the burn by name. The simulation refuses the same.
#[test]
fn a_bad_split_is_refused_and_nothing_moves() {
    let (mut c, alice) = balanced(16, 1_000_000 * ATOM);
    let supply = c.state().supply.u128();
    let amount = supply / 100;
    let before = (c.snapshot().1, c.lst(&alice));
    assert_eq!(
        hatom::quote::MAX_EXIT_LEGS,
        50,
        "the refusal's text says 50"
    );

    let stranger = "cosmosvaloper1stranger".to_string();
    let entry = |validator: String, weight_bps: u32| BasketEntry {
        validator,
        weight_bps,
    };
    let cases: Vec<(Vec<BasketEntry>, u128, String)> = vec![
        (
            split(&[(0, 5_000), (1, 4_999)]).unwrap(),
            amount,
            "invalid split: shares must sum to 10000".into(),
        ),
        (
            split(&[(0, 5_000), (1, 5_001)]).unwrap(),
            amount,
            "invalid split: shares must sum to 10000".into(),
        ),
        (
            split(&[(0, u32::MAX), (1, u32::MAX), (2, 10_002)]).unwrap(),
            amount,
            "invalid split: shares must sum to 10000".into(),
        ),
        (vec![], amount, "invalid split: 1 to 50 legs".into()),
        (
            (0..51)
                .map(|i| entry(val(i % 16), if i == 0 { 9_950 } else { 1 }))
                .collect(),
            amount,
            "invalid split: 1 to 50 legs".into(),
        ),
        (
            split(&[(0, 5_000), (1, 2_500), (0, 2_500)]).unwrap(),
            amount,
            "invalid split: a validator twice".to_string(),
        ),
        (
            split(&[(0, 10_000), (1, 0)]).unwrap(),
            amount,
            "invalid split: a share of 0".to_string(),
        ),
        (
            vec![entry(val(0), 5_000), entry(stranger.clone(), 5_000)],
            amount,
            format!("validator {stranger} is not in the basket"),
        ),
    ];

    for (split, amount, want) in cases {
        let err = c
            .exec(
                &alice,
                &[Coin::new(amount, lst_denom())],
                ExecuteMsg::Burn {
                    recipient: None,
                    share_owner: None,
                    max_legs: None,
                    split: Some(split),
                    min_out: None,
                },
            )
            .unwrap_err();
        assert_eq!(err, want);
    }
    // A tenth of the pool, 90 % of it through one validator of 16: more than it holds.
    let held = c
        .q::<hatom::msg::BasketResponse>(QueryMsg::Basket {})
        .validators[3]
        .delegated
        .u128();
    let legs = [(8usize, 1_000u32), (3, 9_000)];
    let err = c
        .exec(
            &alice,
            &[Coin::new(supply / 10, lst_denom())],
            burn_split(&legs, None),
        )
        .unwrap_err();
    assert!(
        err.starts_with(&format!(
            "validator {} holds {held}, its share of the payout needs ",
            val(3)
        )) && err.ends_with(": use a smaller amount or another split"),
        "{err}"
    );

    let quoted = c
        .try_q::<BurnSimulation>(QueryMsg::SimulateBurn {
            amount: (supply / 10).into(),
            max_legs: None,
            split: split(&legs),
        })
        .unwrap_err();
    assert!(quoted.contains(&err), "{quoted}");
    assert_eq!((c.snapshot().1, c.lst(&alice)), before, "nothing moved");
    c.check_invariants();
}

/// A leg under the removal floor (a thousandth of a token) is folded into the largest leg, as the
/// default plan folds its dust: one share fewer, never a refusal, and a penalty within rounding of
/// the burn through the other leg alone.
#[test]
fn a_dust_leg_of_a_split_is_folded() {
    let (mut c, alice) = balanced(16, 1_000_000 * ATOM);
    let fresh = c.snapshot();
    let legs = [(5usize, 9_999u32), (6, 1)];
    // 1 bps of 5 ATOM is 500 base units, under the floor of 1 000: one share.
    let res = c
        .exec(
            &alice,
            &[Coin::new(5 * ATOM, lst_denom())],
            burn_split(&legs, None),
        )
        .unwrap();
    let out: u128 = attr(&res, "out").parse().unwrap();
    assert_eq!(shares(&res), vec![(val(5), out)]);
    c.check_invariants();

    c.restore(fresh.clone());
    let alone = c.burn(&alice, 5 * ATOM, Some(5)).unwrap();
    assert_eq!(
        (attr(&res, "out"), attr(&res, "imbalance_fee")),
        (attr(&alone, "out"), attr(&alone, "imbalance_fee"))
    );

    c.restore(fresh.clone());
    // 1 bps of 20 ATOM is at the floor or above: its own share.
    let res = c
        .exec(
            &alice,
            &[Coin::new(20 * ATOM, lst_denom())],
            burn_split(&legs, None),
        )
        .unwrap();
    let out: u128 = attr(&res, "out").parse().unwrap();
    assert_eq!(
        shares(&res),
        vec![(val(5), out - out / 10_000), (val(6), out / 10_000)]
    );
    assert!(out / 10_000 >= 1_000);
    c.check_invariants();

    c.restore(fresh.clone());
    // Only dust: nothing to fold into, the burn is not refused for it.
    let res = c
        .exec(
            &alice,
            &[Coin::new(1_500u128, lst_denom())],
            burn_split(&[(5, 5_000), (6, 5_000)], None),
        )
        .unwrap();
    assert_eq!(shares(&res).len(), 2);
    c.check_invariants();
}

/// `min_out` on every operation of a caller: a default burn, a mint of the
/// bond denom and a deposit of LSM shares are refused a unit under what the caller asked, with
/// nothing moved, and go at it.
#[test]
fn min_out_guards_every_operation() {
    let (mut c, alice) = balanced(16, 1_000_000 * ATOM);
    let below = |got: u128| format!("{got} is below the minimum asked ({})", got + 1);
    // The default plan's burn.
    let q: BurnSimulation = c.q(QueryMsg::SimulateBurn {
        amount: (500 * ATOM).into(),
        max_legs: None,
        split: None,
    });
    let burn = |min: u128| ExecuteMsg::Burn {
        recipient: None,
        share_owner: None,
        max_legs: None,
        split: None,
        min_out: Some(min.into()),
    };
    let before = c.snapshot().1;
    assert_eq!(
        c.exec(
            &alice,
            &[Coin::new(500 * ATOM, lst_denom())],
            burn(q.out.u128() + 1)
        )
        .unwrap_err(),
        below(q.out.u128())
    );
    assert_eq!(c.snapshot().1, before, "nothing moved");
    assert_eq!(
        attr(
            &c.exec(
                &alice,
                &[Coin::new(500 * ATOM, lst_denom())],
                burn(q.out.u128())
            )
            .unwrap(),
            "out"
        ),
        q.out.to_string()
    );

    // A mint of the bond denom, pinned (a penalty) and not.
    c.give(&alice, BOND, 2_000 * ATOM);
    for validator in [None, Some(val(1))] {
        let q: MintSimulation = c.q(QueryMsg::SimulateMintNative {
            amount: (700 * ATOM).into(),
            validator: validator.clone(),
            max_legs: None,
        });
        let mint = |min: u128| ExecuteMsg::MintFromNative {
            validator: validator.clone(),
            recipient: None,
            max_legs: None,
            min_out: Some(min.into()),
        };
        let before = c.snapshot().1;
        assert_eq!(
            c.exec(
                &alice,
                &[Coin::new(700 * ATOM, BOND)],
                mint(q.minted.u128() + 1)
            )
            .unwrap_err(),
            below(q.minted.u128())
        );
        assert_eq!(c.snapshot().1, before, "nothing moved");
        assert_eq!(
            attr(
                &c.exec(
                    &alice,
                    &[Coin::new(700 * ATOM, BOND)],
                    mint(q.minted.u128())
                )
                .unwrap(),
                "minted"
            ),
            q.minted.to_string()
        );
    }
    // A deposit of two validators' shares, priced once at its last redeem: the guard is there.
    let (d0, d2) = (format!("{}/900", val(0)), format!("{}/901", val(2)));

    c.give(&alice, &d0, 300 * ATOM);
    c.give(&alice, &d2, 700 * ATOM);
    let q: MintSimulation = c.q(QueryMsg::SimulateDeposit {
        shares: vec![
            Allocation {
                validator: val(0),
                amount: (300 * ATOM).into(),
            },
            Allocation {
                validator: val(2),
                amount: (700 * ATOM).into(),
            },
        ],
    });
    let funds = [Coin::new(300 * ATOM, &d0), Coin::new(700 * ATOM, &d2)];
    let before = (c.snapshot().1, c.lst(&alice));
    assert_eq!(
        c.exec(
            &alice,
            &funds,
            ExecuteMsg::MintFromLsm {
                recipient: None,
                min_out: Some(q.minted + cosmwasm_std::Uint128::one())
            }
        )
        .unwrap_err(),
        below(q.minted.u128())
    );
    assert_eq!((c.snapshot().1, c.lst(&alice)), before, "nothing moved");

    c.exec(
        &alice,
        &funds,
        ExecuteMsg::MintFromLsm {
            recipient: None,
            min_out: Some(q.minted),
        },
    )
    .unwrap();

    assert_eq!(c.lst(&alice) - before.1, q.minted.u128());
    c.check_invariants();
}

/// Path independence holds through the fallback: the penalty charged is the exact imbalance
/// difference of the removal made, so no loop of deposits and widened burns pays out. Under the
/// worst settings (and on honest params), on a basket the loop itself unbalances, a trader ends
/// with no more than it put in, and the rate never goes down.
#[test]
fn no_loop_through_the_fallback_pays_out() {
    for (attacked, lambda) in [(true, 1_000), (true, 10), (false, 10)] {
        let (mut c, _) = balanced(7, 100_000 * ATOM);

        // Rebates as large as the compiled bounds allow, from a full budget.
        c.set_params(|p| p.imbalance.max_rebate_bps = 500);
        let trader = c.addr("trader");
        let mut x = 0xC0FF_EE11_u64;
        let (mut put, mut got, mut widened) = (0u128, 0u128, 0);

        for step in 0..160 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // One steepness for the whole loop; the deposits
            // under the widest fee limit, the exits under the worst.
            c.set_params(|p| {
                p.imbalance.lambda = Decimal256::percent(lambda);
                p.imbalance.max_fee_bps = 2_000;
                (p.default_legs, p.max_legs) = (4, 50);
            });
            let rate = c.rate();
            let amount = (1 + x % 3_000) as u128 * ATOM;

            if x % 3 != 0 {
                if c.mint(&trader, amount, Some((x % 7) as usize)).is_ok() {
                    put += amount;
                } else {
                    // Not taken: the tokens given for it don't count.
                    let s = c.st.clone();

                    *s.borrow_mut()
                        .bank
                        .get_mut(&(trader.to_string(), BOND.to_string()))
                        .unwrap() -= amount;
                }
            } else {
                let held = c.lst(&trader);

                if held == 0 {
                    continue;
                }
                if attacked {
                    settings(&mut c, &|p| worst(p, lambda, 1));
                }
                let res = c
                    .burn(&trader, held.min(amount), None)
                    .unwrap_or_else(|e| panic!("step {step}: {e}"));

                got += attr(&res, "out").parse::<u128>().unwrap();
                widened += res
                    .attributes
                    .iter()
                    .filter(|a| a.key == "widened_to")
                    .count();
            }

            c.check_invariants();
            assert!(c.rate() >= rate, "step {step}: the rate went down");
        }
        // Out for good: what is left, over the whole basket.
        let held = c.lst(&trader);

        if held > 0 {
            got += attr(
                &c.exec(
                    &trader,
                    &[Coin::new(held, lst_denom())],
                    ExecuteMsg::Burn {
                        recipient: None,
                        share_owner: None,
                        max_legs: Some(50),
                        split: None,
                        min_out: None,
                    },
                )
                .unwrap(),
                "out",
            )
            .parse::<u128>()
            .unwrap();
        }

        assert!(
            got <= put,
            "attacked {attacked}, steepness {lambda}%: put {put}, got {got}"
        );
        assert_eq!(widened > 0, attacked, "the fallback ran: {widened}");
    }
}

/// The simulation plans a burn with the execution's own planner: a quote is the execution through
/// the fallback too.
#[test]
fn the_simulation_quotes_a_widened_exit_exactly() {
    let (mut c, alice) = balanced(16, 1_000_000 * ATOM);

    // Unbalance it, so the stages differ.
    c.mint(&alice, 30_000 * ATOM, Some(2)).unwrap();
    c.mint(&alice, 9_000 * ATOM, Some(11)).unwrap();
    let fresh = c.snapshot();
    let mut seen = std::collections::BTreeSet::new();

    for (cap, legs) in [(0u32, 1u32), (1, 1), (3, 2), (10, 1), (40, 4), (500, 4)] {
        for amount in [50 * ATOM, 20_000 * ATOM, 150_000 * ATOM] {
            settings(&mut c, &|p| {
                worst(p, 100, legs);
                p.imbalance.max_fee_bps = cap;
            });
            let q: BurnSimulation = c.q(QueryMsg::SimulateBurn {
                amount: amount.into(),
                max_legs: None,
                split: None,
            });
            let res = c.burn(&alice, amount, None).unwrap();
            assert_eq!(
                (q.out.to_string(), q.imbalance_fee.to_string()),
                (attr(&res, "out"), attr(&res, "imbalance_fee")),
                "cap {cap}, {legs} legs, {amount}"
            );
            assert_eq!(
                q.allocation.len(),
                res.attributes
                    .iter()
                    .filter(|a| a.key == "lsm_share")
                    .count()
            );

            seen.insert(q.allocation.len());
            c.restore(fresh.clone());
        }
    }

    assert!(
        seen.len() >= 4 && seen.contains(&16),
        "stages seen: {seen:?}"
    );
}

/// A basket larger than the fan-out's compiled maximum: the fallback stops at the 50 most
/// over-weight validators (each leg is a `MsgTokenizeShares`: the whole of the largest basket
/// would fit no block), more only to cover the amount. The burn is never refused; what it
/// pays there is the exact penalty of that removal, small.
#[test]
fn a_basket_above_fifty_validators_exits_over_fifty_legs() {
    // 125 validators at 80 bps each.
    let n = 125;
    let mut c = Chain::new(n, &vec![80; n]);
    let seed = c.addr("seed");

    c.mint(&seed, (200 + 50 * n as u128) * ATOM, None).unwrap();
    let alice = c.addr("alice");

    // Stake on every validator (a deposit goes to the 50 most under-weight at the most), then
    // each one topped up to the largest: level.
    for _ in 0..8 {
        c.give(&alice, BOND, 20_000 * ATOM);
        c.exec(
            &alice,
            &[Coin::new(20_000 * ATOM, BOND)],
            ExecuteMsg::MintFromNative {
                validator: None,
                recipient: None,
                max_legs: Some(50),
                min_out: None,
            },
        )
        .unwrap();
    }
    let held = |c: &Chain| -> Vec<u128> {
        c.q::<hatom::msg::BasketResponse>(QueryMsg::Basket {})
            .validators
            .iter()
            .map(|v| v.delegated.u128())
            .collect()
    };
    let before = held(&c);
    let hi = *before.iter().max().unwrap();

    for (i, x) in before.iter().enumerate().filter(|(_, x)| **x < hi) {
        c.mint(&alice, hi - x, Some(i)).unwrap();
    }

    assert!(held(&c).iter().all(|x| *x == hi), "level at {hi}");

    let amount = c.state().supply.u128() / 10;
    let legs = |res: &cosmwasm_std::Response| {
        res.attributes
            .iter()
            .filter(|a| a.key == "lsm_share")
            .count()
    };
    let bps = |res: &cosmwasm_std::Response| {
        attr(res, "imbalance_fee").parse::<u128>().unwrap() * 10_000
            / attr(res, "value").parse::<u128>().unwrap()
    };
    let fresh = c.snapshot();

    // Every stage up to the 50 legs, never refused. A tenth of the pool from 50 of 125 validators
    // at the steepest setting (10): about 1.3%.
    settings(&mut c, &|p| worst(p, 1_000, 1));
    let res = c.burn(&alice, amount, None).unwrap();
    assert_eq!(
        (legs(&res), attr(&res, "widened_to")),
        (50, "50".to_string())
    );
    assert!((100..=150).contains(&bps(&res)), "{} bps", bps(&res));
    c.check_invariants();

    c.restore(fresh.clone());
    // At the Hub's steepness: under 2 bps.
    settings(&mut c, &|p| worst(p, 10, 1));
    let res = c.burn(&alice, amount, None).unwrap();
    assert_eq!(legs(&res), 50);
    assert!(bps(&res) <= 2, "{} bps", bps(&res));

    c.restore(fresh);
    // More than 50 validators' worth: the legs it takes to cover it, as ever.
    settings(&mut c, &|p| worst(p, 10, 1));
    let half = c.lst(&alice).min(c.state().supply.u128() / 2);
    let res = c.burn(&alice, half, None).unwrap();
    assert!(legs(&res) > 50, "{} legs", legs(&res));
}

/// The proof that no loop pays out names no chooser
/// of an exit's direction, so it must hold when the trader picks every direction itself. Random
/// loops of mints and split burns on baskets other holders left unbalanced with a funded budget,
/// each operation the trader's best response on the state of the moment: a mint through the
/// validator (or the default plan) that mints most, a burn by the split that pays most among
/// every one-leg split, every pair of validators on a grid of shares, random triples and the
/// basket's own weights (the simulation quotes them with the contract's code, and the execution pays the
/// quote). Then:
/// - the rate never falls, at any operation;
/// - every penalty and rebate together telescope: `Σ (penalty − rebate) ≥ Φ(end) − Φ(start)`
///   (the penalty is exact, the rebate at most the exact improvement);
/// - the trader ends with no more than it put in plus what the imbalance budget gave up (the
///   rebates of the rebalancing it did, which is the budget's purpose): never the holders' value.
#[test]
fn no_loop_of_best_response_splits_takes_more_than_the_budget_gives() {
    use hatom::math::{imbalance, Slot};
    let (mut rebated, mut multi_leg, mut gained) = (0u32, 0u32, 0u32);

    for (seed, n, lambda, rebate_bps) in [
        (0xA11CE_u64, 3usize, 10u64, 500u32),
        (0xB0B, 4, 40, 500),
        (0xCAFE, 5, 10, 100),
        (0xD00D, 7, 40, 100),
        (0xE66, 4, 10, 500),
        (0xF00D, 3, 40, 500),
    ] {
        let (mut c, alice) = balanced(n, 100_000 * ATOM);

        c.set_params(|p| {
            p.imbalance.lambda = Decimal256::percent(lambda);
            p.imbalance.max_rebate_bps = rebate_bps;
            p.imbalance.max_fee_bps = 2_000;
        });
        let mut x = seed;
        let mut next = move |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };

        // Other holders unbalance the basket, and their penalties fund the budget. No rewards
        // accrue: what the trader ends with is the loop's doing alone.
        c.st.borrow_mut().rate = 0;
        for _ in 0..3 {
            c.mint(
                &alice,
                (5_000 + next(15_000)) as u128 * ATOM,
                Some(next(n as u64) as usize),
            )
            .unwrap();
        }
        c.advance(86_400 * 30);
        let phi = |c: &Chain| {
            let b: hatom::msg::BasketResponse = c.q(QueryMsg::Basket {});
            let slots: Vec<Slot> = b
                .validators
                .iter()
                .map(|v| Slot {
                    weight_bps: v.weight_bps,
                    amount: v.delegated,
                })
                .collect();

            imbalance(&slots, Decimal256::percent(lambda))
        };
        let (budget0, phi0) = (c.state().imbalance_budget.u128(), phi(&c));
        assert!(budget0 > 0, "seed {seed:#x}: a funded budget");

        let trader = c.addr("trader");
        let (mut put, mut got, mut fees) = (0u128, 0u128, 0i128);
        let fee = |res: &cosmwasm_std::Response| {
            attr(res, "imbalance_fee").parse::<i128>().unwrap()
                - attr(res, "imbalance_rebate").parse::<i128>().unwrap()
        };

        for step in 0..48 {
            let rate = c.rate();
            let what = format!("seed {seed:#x} step {step}");

            if next(5) < 2 {
                // A mint by the best of every validator and the default plan.
                let amount = (1 + next(8_000)) as u128 * ATOM;
                let best = (0..=n)
                    .filter_map(|v| {
                        let validator = (v < n).then(|| val(v));
                        let q = c
                            .try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
                                amount: amount.into(),
                                validator,
                                max_legs: None,
                            })
                            .ok()?;

                        Some((q.minted.u128(), v))
                    })
                    .max();
                let Some((minted, v)) = best else { continue };
                let res = c
                    .mint(&trader, amount, (v < n).then_some(v))
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_eq!(attr(&res, "minted"), minted.to_string(), "{what}");

                put += amount;
                fees += fee(&res);
                rebated += (fee(&res) < 0) as u32;
            } else {
                let held = c.lst(&trader);

                if held == 0 {
                    continue;
                }
                let amount = held.min((1 + next(8_000)) as u128 * ATOM);
                let weights: Vec<(usize, u32)> = c
                    .q::<hatom::msg::BasketResponse>(QueryMsg::Basket {})
                    .validators
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (i, v.weight_bps))
                    .filter(|w| w.1 > 0)
                    .collect();
                let mut candidates: Vec<Vec<(usize, u32)>> =
                    (0..n).map(|v| vec![(v, 10_000)]).collect();

                for a in 0..n {
                    for b in a + 1..n {
                        candidates
                            .extend((1..10).map(|k| vec![(a, k * 1_000), (b, 10_000 - k * 1_000)]));
                    }
                }
                for _ in 0..6 {
                    let (a, s1, s2) = (
                        next(n as u64) as usize,
                        1 + next(9_998) as u32,
                        1 + next(9_998) as u32,
                    );
                    let (lo, hi) = (s1.min(s2), s1.max(s2));

                    if n >= 3 && lo < hi {
                        candidates.push(vec![
                            (a, lo),
                            ((a + 1) % n, hi - lo),
                            ((a + 2) % n, 10_000 - hi),
                        ]);
                    }
                }
                candidates.push(weights);
                let best = candidates
                    .iter()
                    .enumerate()
                    .filter_map(|(i, legs)| {
                        let q = c
                            .try_q::<BurnSimulation>(QueryMsg::SimulateBurn {
                                amount: amount.into(),
                                max_legs: None,
                                split: split(legs),
                            })
                            .ok()?;

                        Some((q.out.u128(), i))
                    })
                    .max();
                let Some((out, i)) = best else { continue };
                let res = c
                    .exec(
                        &trader,
                        &[Coin::new(amount, lst_denom())],
                        burn_split(&candidates[i], Some(out)),
                    )
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_eq!(
                    attr(&res, "out"),
                    out.to_string(),
                    "{what}: the execution pays the quote"
                );

                got += out;
                fees += fee(&res);
                rebated += (fee(&res) < 0) as u32;
                multi_leg += (shares(&res).len() > 1) as u32;
            }

            c.check_invariants();
            assert!(c.rate() >= rate, "{what}: the rate went down");
        }
        // Out for good: what is left, by the best one-leg split or the default plan over the
        // whole basket.
        let held = c.lst(&trader);

        if held > 0 {
            let rate = c.rate();
            let res = c
                .exec(
                    &trader,
                    &[Coin::new(held, lst_denom())],
                    ExecuteMsg::Burn {
                        recipient: None,
                        share_owner: None,
                        max_legs: Some(50),
                        split: None,
                        min_out: None,
                    },
                )
                .unwrap();

            got += attr(&res, "out").parse::<u128>().unwrap();
            fees += fee(&res);

            assert!(
                c.rate() >= rate,
                "seed {seed:#x}: the rate went down at the last burn"
            );
        }
        let (budget1, phi1) = (c.state().imbalance_budget.u128(), phi(&c));
        let units =
            |x: cosmwasm_std::Uint256| cosmwasm_std::Uint128::try_from(x).unwrap().u128() as i128;
        let moved = units(phi1) - units(phi0);
        assert!(
            fees >= moved,
            "seed {seed:#x}: the fees {fees} telescope to at least the imbalance's change {moved}"
        );

        let (profit, drain) = (got as i128 - put as i128, budget0 as i128 - budget1 as i128);
        assert!(
            profit <= drain,
            "seed {seed:#x}: put {put}, got {got}: {profit} more, the budget gave up {drain}"
        );

        gained += (profit > 0) as u32;
    }

    assert!(
        rebated > 20 && multi_leg > 10,
        "{rebated} rebated operations, {multi_leg} burns over several validators"
    );
    // The budget does pay for rebalancing (its purpose): the bound above is not vacuous.
    assert!(gained > 0, "no loop ended above what it put in");
}
