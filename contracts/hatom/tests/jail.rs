//! `ReportJailed`, driven through the contract's entry points with a mocked chain: staking
//! (bonded set, delegations) and bank (supply). The chain refuses the single-validator gRPC query
//! (cosmwasm-std's mock serves none), so every reading is the whole set's, counted.

use cosmwasm_std::testing::{
    message_info, mock_dependencies, mock_env, MockApi, MockQuerier, MockStorage,
};
use cosmwasm_std::{
    Addr, Coin, Decimal, Decimal256, Empty, Env, FullDelegation, OwnedDeps, Response, StdError,
    StdResult, Timestamp, Uint128, Validator,
};
use std::cell::Cell;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};

use cosmwasm_std::{from_json, Querier, QuerierResult};
use hatom::contract::{execute, instantiate, query};
use hatom::error::ContractError;
use hatom::msg::{
    BasketEntry, BasketResponse, BurnSimulation, ExecuteMsg, ImbalanceParams, InstantiateMsg,
    MintSimulation, Params, QueryMsg, RateResponse, StateResponse,
};
use hatom::state::{ACCOUNTING, BASKET, CONFIG, OP_GUARD};

const BOND: &str = "uatom";
const ATOM: u128 = 1_000_000;
const T0: u64 = 1_700_000_000;
const UNBONDING: u64 = 21 * 86_400;
const DELAY: u64 = UNBONDING / 3;
const COOLDOWN: u64 = 3_600;
/// The reporter's sighting period in these tests: under the cap, so counts are exact.
const SIGHT: u64 = 3 * 3_600;
/// Unsighted time counted per gap between sightings: 6 hours (DELAY / 28).
const CAP: u64 = DELAY / 28;
const V: [&str; 3] = [
    "cosmosvaloper1one",
    "cosmosvaloper1two",
    "cosmosvaloper1three",
];

fn denom() -> String {
    format!("factory/{}/hatom", mock_env().contract.address)
}

/// The split of a burn whose whole payout leaves through `V[i]`.
fn one_leg(i: usize) -> Vec<BasketEntry> {
    vec![BasketEntry {
        validator: V[i].into(),
        weight_bps: 10_000,
    }]
}

/// The mock chain, counting `AllValidators` queries (the expensive bonded-set query).
struct Counting {
    inner: MockQuerier,
    all_validators: Cell<u32>,
}

impl Querier for Counting {
    fn raw_query(&self, bin: &[u8]) -> QuerierResult {
        if bin.windows(14).any(|w| w == b"all_validators") {
            self.all_validators.set(self.all_validators.get() + 1);
        }
        self.inner.raw_query(bin)
    }
}

impl Deref for Counting {
    type Target = MockQuerier;
    fn deref(&self) -> &MockQuerier {
        &self.inner
    }
}

impl DerefMut for Counting {
    fn deref_mut(&mut self) -> &mut MockQuerier {
        &mut self.inner
    }
}

struct T {
    deps: OwnedDeps<MockStorage, MockApi, Counting, Empty>,
    admin: Addr,
    me: Addr,
    bonded: [bool; 3],
    /// Commission rates, in percent (the maximum is 20%).
    commission: [u64; 3],
    /// Delegated tokens per validator, in ATOM base units.
    stake: [u128; 3],
    supply: u128,
    now: u64,
}

fn params() -> Params {
    Params {
        max_validator_commission: Decimal::percent(20),
        max_basket_size: Some(10),
        imbalance: ImbalanceParams {
            lambda: Decimal256::percent(10),
            max_fee_bps: 500,
            max_rebate_bps: 100,
            budget_cap_bps: 100,
        },
        rebate_cooldown_s: COOLDOWN,
        unbonding_time_s: UNBONDING,
        release_floor_s: 3_600,
        default_legs: 4,
        max_legs: 50,
    }
}

fn basket(w: &[(usize, u32)]) -> Vec<BasketEntry> {
    w.iter()
        .map(|&(i, weight_bps)| BasketEntry {
            validator: V[i].into(),
            weight_bps,
        })
        .collect()
}

/// A contract over `weights` holding `stake` (supply = total stake, so the rate is ~1), with an
/// imbalance budget at its cap (1% of the delegations) so rebates would be payable.
fn setup(weights: &[(usize, u32)], stake: [u128; 3]) -> T {
    let d = mock_dependencies();
    let deps = OwnedDeps {
        storage: d.storage,
        api: d.api,
        querier: Counting {
            inner: d.querier,
            all_validators: Cell::new(0),
        },
        custom_query_type: PhantomData,
    };
    let admin = deps.api.addr_make("admin");
    let mut t = T {
        deps,
        admin: admin.clone(),
        me: mock_env().contract.address,
        bonded: [true; 3],
        commission: [5; 3],
        stake: [0; 3],
        supply: 0,
        now: 0,
    };

    t.sync();
    let msg = InstantiateMsg {
        admin: admin.to_string(),
        subdenom: "hatom".into(),
        name: "h".into(),
        symbol: "H".into(),
        description: String::new(),
        basket: basket(weights),
        fee_bps: 0,
        fee_recipient: admin.to_string(),
        operators: vec![],
        params: params(),
        initial_deposit: Uint128::new(ATOM),
    };
    let env = t.env();

    instantiate(
        t.deps.as_mut(),
        env,
        message_info(&admin, &[Coin::new(11 * ATOM, BOND)]),
        msg,
    )
    .unwrap();
    t.stake = stake;
    t.supply = stake.iter().sum();
    t.sync();
    ACCOUNTING
        .update(t.deps.as_mut().storage, |mut a| -> StdResult<_> {
            a.imbalance_budget = Uint128::new(stake.iter().sum::<u128>() / 100);
            Ok(a)
        })
        .unwrap();
    t
}

/// A basket validator's record, flattened.
#[derive(Debug, Default)]
struct Rec {
    delegated: Uint128,
    jailed_since: Option<Timestamp>,
    removable_at: Option<Timestamp>,
    out_served_s: Option<u64>,
    bonded_served_s: Option<u64>,
    seen_bonded_at: Option<Timestamp>,
    clears_at: Option<Timestamp>,
}

impl T {
    fn env(&self) -> Env {
        let mut e = mock_env();

        e.block.time = Timestamp::from_seconds(T0 + self.now);
        e
    }

    /// Push the bonded set, delegations and supply to the mocked chain.
    fn sync(&mut self) {
        let validators: Vec<Validator> = (0..3)
            .filter(|&i| self.bonded[i])
            .map(|i| {
                Validator::create(
                    V[i].into(),
                    Decimal::percent(self.commission[i]),
                    Decimal::percent(20),
                    Decimal::percent(1),
                )
            })
            .collect();
        let delegations: Vec<FullDelegation> = (0..3)
            .filter(|&i| self.stake[i] > 0)
            .map(|i| {
                let c = Coin::new(self.stake[i], BOND);

                FullDelegation::create(self.me.clone(), V[i].into(), c.clone(), c, vec![])
            })
            .collect();

        self.deps
            .querier
            .staking
            .update(BOND, &validators, &delegations);
        // The contract's own accounting follows its delegations (`AssertInvariants` re-syncs it).
        for (v, stake) in V.iter().zip(self.stake) {
            let _ = BASKET.update(self.deps.as_mut().storage, v, |s| -> StdResult<_> {
                let mut s = s.ok_or_else(|| StdError::generic_err("not in basket"))?;

                s.expected = Uint128::new(stake);
                Ok(s)
            });
        }
        // So do its books of the supply (`minted − burned`), as its own mints and burns would.
        let _ = ACCOUNTING.update(self.deps.as_mut().storage, |mut a| -> StdResult<_> {
            let books = a.minted - a.burned;
            let supply = Uint128::new(self.supply);

            if supply > books {
                a.minted += supply - books;
            } else {
                a.burned += books - supply;
            }
            Ok(a)
        });
        let holder = self.deps.api.addr_make("holder");

        self.deps
            .querier
            .bank
            .update_balance(holder, vec![Coin::new(self.supply, denom())]);
    }

    fn jail(&mut self, i: usize, jailed: bool) {
        self.bonded[i] = !jailed;
        self.sync();
    }

    fn report(&mut self, i: usize) -> Result<Response, ContractError> {
        let anyone = self.deps.api.addr_make("anyone");
        let env = self.env();

        execute(
            self.deps.as_mut(),
            env,
            message_info(&anyone, &[]),
            ExecuteMsg::ReportJailed {
                validator: V[i].into(),
            },
        )
    }

    fn update_basket(&mut self, w: &[(usize, u32)]) -> Result<Response, ContractError> {
        let (admin, env) = (self.admin.clone(), self.env());

        execute(
            self.deps.as_mut(),
            env,
            message_info(&admin, &[]),
            ExecuteMsg::SetBasket { basket: basket(w) },
        )
    }

    fn q<R: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> R {
        from_json(query(self.deps.as_ref(), self.env(), msg).unwrap()).unwrap()
    }

    fn try_q<R: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> StdResult<R> {
        query(self.deps.as_ref(), self.env(), msg).map(|b| from_json(b).unwrap())
    }

    fn basket(&self) -> BasketResponse {
        self.q(QueryMsg::Basket {})
    }

    fn v(&self, i: usize) -> Rec {
        let v = self
            .basket()
            .validators
            .into_iter()
            .find(|v| v.validator == V[i])
            .unwrap();
        let j = v.jail;

        Rec {
            delegated: v.delegated,
            jailed_since: j.as_ref().map(|j| j.jailed_since),
            removable_at: j.as_ref().and_then(|j| j.removable_at),
            out_served_s: j.as_ref().map(|j| j.out_served_s),
            bonded_served_s: j.as_ref().map(|j| j.bonded_served_s),
            seen_bonded_at: j.as_ref().and_then(|j| j.seen_bonded_at),
            clears_at: j.as_ref().and_then(|j| j.clears_at),
        }
    }

    /// Target weights by validator index (0 when not in the basket).
    fn weights(&self) -> [u32; 3] {
        let b = self.basket();

        [0, 1, 2].map(|i| {
            b.validators
                .iter()
                .find(|v| v.validator == V[i])
                .map_or(0, |v| v.weight_bps)
        })
    }

    /// The reporter: report validator `i` every `SIGHT` until `until` (the validator staying as it
    /// is), then move the clock to `until`.
    fn watch(&mut self, i: usize, until: u64) {
        while self.now + SIGHT < until {
            self.now += SIGHT;
            let _ = self.report(i);
        }
        self.now = until;
    }

    fn served(&self, i: usize) -> (u64, u64) {
        let v = self.v(i);

        (v.out_served_s.unwrap_or(0), v.bonded_served_s.unwrap_or(0))
    }

    fn jailed_since(&self, i: usize) -> Option<Timestamp> {
        self.basket()
            .validators
            .into_iter()
            .find(|v| v.validator == V[i])
            .and_then(|v| v.jail.map(|j| j.jailed_since))
    }

    /// `Compound` (no rewards pending: the sighting is what matters here).
    fn compound(&mut self) -> Response {
        let (bot, env) = (self.deps.api.addr_make("bot"), self.env());
        let res = execute(
            self.deps.as_mut(),
            env,
            message_info(&bot, &[]),
            ExecuteMsg::Compound {},
        )
        .unwrap();

        // The mocked chain doesn't run the response: stand in for its AssertInvariants.
        OP_GUARD.remove(self.deps.as_mut().storage);
        self.sync();
        res
    }

    fn paused(&self) -> bool {
        let s: StateResponse = self.q(QueryMsg::State {});

        s.rebates_paused
    }

    fn burn(&self, lsd: u128, validator: Option<usize>) -> BurnSimulation {
        self.q(QueryMsg::SimulateBurn {
            amount: Uint128::new(lsd),
            max_legs: None,
            split: validator.map(one_leg),
        })
    }

    fn mint(&self, amount: u128, validator: Option<usize>) -> MintSimulation {
        self.q(QueryMsg::SimulateMintNative {
            amount: Uint128::new(amount),
            validator: validator.map(|i| V[i].into()),
            max_legs: None,
        })
    }

    /// Apply a simulated burn to the mocked chain, as executing it would.
    fn apply_burn(&mut self, lsd: u128, sim: &BurnSimulation) {
        for a in &sim.allocation {
            self.stake[V.iter().position(|v| *v == a.validator).unwrap()] -= a.amount.u128();
        }
        self.supply -= lsd;
        self.sync();
    }

    /// The params as a migration would change them.
    fn set_params(&mut self, f: impl FnOnce(&mut Params)) {
        let mut cfg = CONFIG.load(self.deps.as_ref().storage).unwrap();

        f(&mut cfg.params);
        CONFIG.save(self.deps.as_mut().storage, &cfg).unwrap();
    }
}

fn attr(res: &Response, key: &str) -> String {
    res.attributes
        .iter()
        .find(|a| a.key == key)
        .unwrap_or_else(|| panic!("no {key}"))
        .value
        .clone()
}

const W532: [(usize, u32); 3] = [(0, 5000), (1, 3000), (2, 2000)];

#[test]
fn record_then_remove_after_the_delay() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);
    // Bonded validators can't be reported.
    assert_eq!(t.report(2), Err(ContractError::NotJailed(V[2].into())));
    assert!(!t.paused());

    t.jail(2, true);
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "action"), attr(&res, "stage")),
        ("report_jailed".into(), "recorded".into())
    );
    assert_eq!(attr(&res, "removable_at"), (T0 + DELAY).to_string());
    assert_eq!(attr(&res, "rebates_paused"), "true");

    let v3 = t.v(2);
    assert_eq!(v3.jailed_since, Some(Timestamp::from_seconds(T0)));
    assert_eq!(v3.removable_at, Some(Timestamp::from_seconds(T0 + DELAY)));
    assert!(t.paused(), "rebates are off while a report is pending");

    // A second report in the same block adds nothing, but succeeds (a reporter's bundled tx can't be
    // made to revert).
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "out_served_s")),
        ("seen".into(), "0".into())
    );

    // Sighted out regularly (a reporter), just before the delay: counted, not removable yet.
    t.watch(2, DELAY - 1);
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "out_served_s")),
        ("seen".into(), (DELAY - 1).to_string())
    );
    assert_eq!(attr(&res, "removable_at"), (T0 + DELAY).to_string());
    assert_eq!(t.jailed_since(2), Some(Timestamp::from_seconds(T0)));
    assert_eq!(t.weights(), [5000, 3000, 2000]);

    t.now = DELAY;
    let res = t.report(2).unwrap();
    assert_eq!(attr(&res, "stage"), "removed");
    assert_eq!(
        attr(&res, "weights"),
        format!("{}:6250,{}:3750", V[0], V[1])
    );
    assert_eq!(
        attr(&res, "rebates_paused_until"),
        (T0 + DELAY + COOLDOWN).to_string()
    );
    // Weight 0, record gone, still held (it's drained by burns), the others scaled up pro rata.
    assert_eq!(t.weights(), [6250, 3750, 0]);
    assert_eq!(t.jailed_since(2), None);
    assert_eq!(t.v(2).delegated.u128(), 1_200 * ATOM);
    // Rebates off for the cooldown after the weight change, then back on.
    assert!(t.paused());

    t.now = DELAY + COOLDOWN;

    assert!(!t.paused());
    // Being removed: it can't be reported again, nor minted into.
    assert_eq!(t.report(2), Err(ContractError::NotInBasket(V[2].into())));

    t.jail(2, false);

    assert!(t
        .try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
            amount: Uint128::new(ATOM),
            max_legs: None,
            validator: Some(V[2].into())
        })
        .is_err());
}

#[test]
fn a_rebonded_validator_is_cleared() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(1, true);
    t.report(1).unwrap();
    // Back in the bonded set: rebates resume at once (nothing is out), and the next report
    // starts the probation; the record stays.
    t.now = 3_600;
    t.jail(1, false);

    assert!(!t.paused());

    let res = t.report(1).unwrap();
    assert_eq!(attr(&res, "stage"), "probation");
    assert_eq!(attr(&res, "out_served_s"), "3600");
    assert_eq!(attr(&res, "clears_at"), (T0 + 3_600 + DELAY).to_string());
    assert_eq!(attr(&res, "rebates_paused"), "false");

    let v2 = t.v(1);
    assert_eq!(v2.jailed_since, Some(Timestamp::from_seconds(T0)));
    assert_eq!(v2.seen_bonded_at, Some(Timestamp::from_seconds(T0 + 3_600)));
    assert_eq!(
        v2.clears_at,
        Some(Timestamp::from_seconds(T0 + 3_600 + DELAY))
    );
    assert_eq!(attr(&t.report(1).unwrap(), "stage"), "seen");

    // Cleared only once it has been bonded for the whole probation.
    t.watch(1, 3_600 + DELAY - 1);
    let res = t.report(1).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "bonded_served_s")),
        ("seen".into(), (DELAY - 1).to_string())
    );

    t.now = 3_600 + DELAY;
    let res = t.report(1).unwrap();
    assert_eq!(attr(&res, "stage"), "cleared");
    assert_eq!(attr(&res, "rebates_paused"), "false");
    assert_eq!(t.jailed_since(1), None);
    assert!(!t.paused());
    assert_eq!(t.report(1), Err(ContractError::NotJailed(V[1].into())));

    // A later jail starts a fresh clock.
    let start = 2 * DELAY;

    t.now = start;
    t.jail(1, true);
    t.report(1).unwrap();
    t.watch(1, start + DELAY - 1);

    assert_eq!(attr(&t.report(1).unwrap(), "stage"), "seen");

    t.now = start + DELAY;

    assert_eq!(attr(&t.report(1).unwrap(), "stage"), "removed");
    assert_eq!(t.weights(), [7143, 0, 2857]);
}

/// A validator back in the set but above the commission maximum: rebates stay off (in `State`
/// and the report's attribute), while its jail record runs as for any bonded one (probation,
/// then cleared): the clocks read the bonded set, the pause the mintable one.
#[test]
fn a_validator_back_above_the_maximum_clears_but_keeps_rebates_off() {
    // v0 over its weight: a burn from it is paid a rebate when rebates are on.
    let mut t = setup(&W532, [5_500 * ATOM, 3_000 * ATOM, 1_500 * ATOM]);

    t.jail(1, true);
    t.report(1).unwrap();
    t.now = 3_600;
    t.commission[1] = 90;
    t.jail(1, false);

    assert!(t.paused());

    let res = t.report(1).unwrap();
    assert_eq!(attr(&res, "stage"), "probation");
    assert_eq!(attr(&res, "rebates_paused"), "true");

    t.watch(1, 3_600 + DELAY);
    let res = t.report(1).unwrap();
    assert_eq!(attr(&res, "stage"), "cleared");
    assert_eq!(attr(&res, "rebates_paused"), "true");
    assert_eq!(t.jailed_since(1), None);
    assert!(t.paused());
    // A burn would be paid a rebate once it is back under the maximum, never before.
    assert!(t.burn(1_000 * ATOM, Some(0)).imbalance_rebate.is_zero());

    t.commission[1] = 20;
    t.sync();

    assert!(!t.paused());
    assert!(!t.burn(1_000 * ATOM, Some(0)).imbalance_rebate.is_zero());

    // Above it again: no record is opened (it is bonded).
    t.commission[1] = 21;
    t.sync();

    assert!(t.paused());
    assert_eq!(t.report(1), Err(ContractError::NotJailed(V[1].into())));

    t.compound();

    assert_eq!(t.jailed_since(1), None);
}

#[test]
fn compounding_advances_the_probation() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.now = 60;
    t.jail(2, false);

    // Seen bonded: probation starts.
    assert_eq!(attr(&t.compound(), "jail_probation"), V[2]);
    assert_eq!(t.jailed_since(2), Some(Timestamp::from_seconds(T0)));
    assert!(!t.paused());

    // Seen out during probation: the out clock runs again; the bonded time is kept.
    t.now = 120;
    t.jail(2, true);

    assert_eq!(attr(&t.compound(), "jail_resumed"), V[2]);
    assert_eq!(t.served(2), (60, 60));

    // Back, and bonded (sighted every 6 hours) until a whole probation is served: cleared.
    t.now = 180;
    t.jail(2, false);
    t.compound();
    let clears = 180 + DELAY - 60;

    while t.now + CAP < clears {
        t.now += CAP;
        let res = t.compound();
        assert!(res.attributes.iter().all(|a| !a.key.starts_with("jail_")));
    }
    t.now = clears;

    assert_eq!(attr(&t.compound(), "jail_cleared"), V[2]);
    assert_eq!(t.jailed_since(2), None);
    assert!(!t.paused());
}

#[test]
fn unknown_or_last_validator() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);
    let anyone = t.deps.api.addr_make("anyone");
    let env = t.env();
    let res = execute(
        t.deps.as_mut(),
        env,
        message_info(&anyone, &[]),
        ExecuteMsg::ReportJailed {
            validator: "cosmosvaloper1nobody".into(),
        },
    );
    assert_eq!(
        res,
        Err(ContractError::NotInBasket("cosmosvaloper1nobody".into()))
    );

    // Nonpayable.
    let env = t.env();
    let res = execute(
        t.deps.as_mut(),
        env,
        message_info(&anyone, &[Coin::new(1u128, BOND)]),
        ExecuteMsg::ReportJailed {
            validator: V[2].into(),
        },
    );
    assert!(matches!(res, Err(ContractError::Payment(_))));

    // A single-validator token: recorded (rebates off), but it can't be removed.
    let mut t = setup(&[(2, 10_000)], [0, 0, 1_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.watch(2, DELAY);

    assert_eq!(
        t.report(2),
        Err(ContractError::LastWeightedValidator(V[2].into()))
    );
    assert_eq!(t.weights(), [0, 0, 10_000]);
}

#[test]
fn admin_edits_while_a_report_is_pending() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();

    // The admin can't keep a validator that isn't bonded...
    assert_eq!(
        t.update_basket(&W532),
        Err(ContractError::NotBonded(V[2].into()))
    );

    // ...so any edit drops it: weight 0 (drained by burns), record cleared, the usual cooldown.
    t.now = 60;
    t.update_basket(&[(0, 6000), (1, 4000)]).unwrap();

    assert_eq!(t.weights(), [6000, 4000, 0]);
    assert_eq!(t.jailed_since(2), None);
    assert_eq!(t.report(2), Err(ContractError::NotInBasket(V[2].into())));

    let s: StateResponse = t.q(QueryMsg::State {});
    assert_eq!(
        s.rebates_paused_until,
        Timestamp::from_seconds(T0 + 60 + COOLDOWN)
    );

    // Once it's back, the admin can re-add it, with a clean record.
    t.jail(2, false);
    t.now = 120;
    t.update_basket(&W532).unwrap();

    assert_eq!(t.weights(), [5000, 3000, 2000]);
    assert_eq!(t.jailed_since(2), None);

    // After a removal by report, too.
    t.jail(2, true);
    t.report(2).unwrap();
    let until = t.now + DELAY;

    t.watch(2, until);
    t.report(2).unwrap();

    assert_eq!(t.weights(), [6250, 3750, 0]);

    t.jail(2, false);
    t.update_basket(&W532).unwrap();

    assert_eq!(t.weights(), [5000, 3000, 2000]);

    // An edit also clears a pending record of a validator it keeps, since it must be bonded then.
    t.jail(1, true);
    t.report(1).unwrap();
    t.jail(1, false);
    t.update_basket(&[(0, 5000), (1, 5000)]).unwrap();

    assert_eq!(t.jailed_since(1), None);
    assert!(t.basket().validators.iter().all(|v| v.jail.is_none()));
}

#[test]
fn burns_drain_a_removed_validator_first() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.watch(2, DELAY);
    t.report(2).unwrap();
    // Default burn: all from the removed validator, no penalty (it moves toward target).
    let b = t.burn(500 * ATOM, None);
    assert_eq!(b.allocation.len(), 1);
    assert_eq!(
        (b.allocation[0].validator.as_str(), b.imbalance_fee),
        (V[2], Uint128::zero())
    );
    assert_eq!(b.imbalance_rebate, Uint128::zero(), "cooldown");

    // After the cooldown, draining it earns a rebate from the budget.
    t.now = DELAY + COOLDOWN;
    let b = t.burn(500 * ATOM, None);
    assert_eq!(b.allocation[0].validator, V[2]);
    assert!(b.imbalance_rebate > Uint128::zero());

    // Past its stake, the rest comes from the most over-weight of the others.
    let b = t.burn(2_500 * ATOM, None);
    let from = |i: usize| {
        b.allocation
            .iter()
            .find(|a| a.validator == V[i])
            .map_or(0, |a| a.amount.u128())
    };
    assert_eq!(from(2), 2_000 * ATOM);
    assert!(from(0) + from(1) > 0);

    // Mints skip it, whatever the bonded set says.
    t.jail(2, false);
    let m = t.mint(1_000 * ATOM, None);
    assert!(m.allocation.iter().all(|a| a.validator != V[2]));
    assert!(t
        .try_q::<MintSimulation>(QueryMsg::SimulateMintNative {
            amount: Uint128::new(ATOM),
            max_legs: None,
            validator: Some(V[2].into())
        })
        .is_err());
}

/// A validator out of the bonded set pauses rebates only: penalties are priced exactly as without it.
#[test]
fn a_pending_report_pauses_rebates_not_penalties() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);
    // Priced while v3 is still bonded (same holdings, same weights).
    let rebated = t.burn(500 * ATOM, None);
    let penalised = t.mint(500 * ATOM, Some(0));
    assert!(
        rebated.imbalance_rebate > Uint128::zero() && penalised.imbalance_fee > Uint128::zero()
    );

    t.jail(2, true);
    t.report(2).unwrap();
    let b = t.burn(500 * ATOM, None);
    assert_eq!(
        (b.imbalance_fee, b.imbalance_rebate),
        (Uint128::zero(), Uint128::zero())
    );

    let names = |s: &BurnSimulation| {
        s.allocation
            .iter()
            .map(|a| a.validator.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&b), names(&rebated));

    let m = t.mint(500 * ATOM, Some(0));
    assert_eq!(
        (m.imbalance_fee, m.imbalance_rebate),
        (penalised.imbalance_fee, Uint128::zero())
    );
}

/// The loop the pause is for. While v3 is jailed and under-weight: burn from the over-weight
/// others, let the report remove v3, then mint the same value back into the others (now
/// under-weight, so free). Without the pause the first leg earns a rebate and the loop pays;
/// with it, the caller gets back at most what they put in.
#[test]
fn no_profitable_round_trip_around_a_removal() {
    for (stake, lsd) in [
        ([5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM], 500 * ATOM),
        ([5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM], 3_000 * ATOM),
        ([6_000 * ATOM, 2_000 * ATOM, 2_000 * ATOM], 1_000 * ATOM),
        ([4_000 * ATOM, 4_000 * ATOM, 500 * ATOM], 700 * ATOM),
    ] {
        let mut t = setup(&W532, stake);
        // Counterfactual: the rebate the first leg would earn without the pause.
        let unpaused = t.burn(lsd, None);

        t.jail(2, true);
        t.report(2).unwrap();

        let out = t.burn(lsd, None);
        assert_eq!(out.imbalance_rebate, Uint128::zero());

        t.apply_burn(lsd, &out);
        t.watch(2, DELAY);
        t.report(2).unwrap();
        let back = t.mint(out.out.u128(), None);
        assert_eq!(
            back.imbalance_fee,
            Uint128::zero(),
            "the way back is free: the counterfactual loop pays its rebate"
        );
        assert!(unpaused.imbalance_rebate > Uint128::zero());
        assert!(
            back.minted.u128() <= lsd,
            "round trip paid out: {} LST back for {lsd}",
            back.minted
        );
    }
}

// ---------------------------------------------------------------------------
// The jail clocks under flapping, outages and unsighted gaps.

/// An operator who rejoins the set for a moment (long enough to be seen bonded by a report or
/// `Compound`) and leaves again must not reset the removal clock. Its time out accumulates; only
/// the moments it was seen back don't count.
#[test]
fn flapping_does_not_restart_the_removal_clock() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    // A few times a week: unjail, get seen bonded (report and compound), self-unbond again; the
    // reporter sights it out every few hours in between.
    for day in [1, 3, 5] {
        t.watch(2, day * 86_400);
        t.jail(2, false);
        let _ = t.report(2);

        t.compound();
        t.now += 600;
        t.jail(2, true);
        let _ = t.report(2);
        assert!(t.paused(), "rebates are off while it's out");
    }
    // Out all the time but 3 × 600 s: removable 1800 s after the delay.
    t.watch(2, DELAY);
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "removable_at")),
        ("seen".into(), (T0 + DELAY + 1_800).to_string())
    );

    t.now = DELAY + 1_800;
    let res = t.report(2).unwrap();
    assert_eq!(attr(&res, "stage"), "removed");
    assert_eq!(attr(&res, "out_served_s"), DELAY.to_string());
    assert_eq!(t.weights(), [6250, 3750, 0]);

    // Rejoining for less than the probation keeps the time served: out 60 s, back almost a
    // probation (sighted), then out for the rest of the delay.
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.now = 60;
    t.jail(2, false);
    let _ = t.report(2);

    t.watch(2, 60 + DELAY - 1);
    t.jail(2, true);
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "out_served_s")),
        ("out".into(), "60".into())
    );
    assert_eq!(
        attr(&res, "removable_at"),
        (T0 + 60 + DELAY - 1 + DELAY - 60).to_string()
    );

    let until = 60 + DELAY - 1 + DELAY - 60;

    t.watch(2, until);

    assert_eq!(attr(&t.report(2).unwrap(), "stage"), "removed");
    assert_eq!(t.weights(), [6250, 3750, 0]);
}

/// The clock is time actually out. Two short outages a delay apart (anyone can push a
/// validator out of a full active set for a couple of blocks) must not remove it.
#[test]
fn two_short_outages_do_not_remove() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.now = 12;
    t.jail(2, false);
    t.report(2).unwrap();
    // A delay later (nobody reported in between), out again for two blocks.
    t.now = DELAY;
    t.jail(2, true);
    let res = t.report(2);
    assert!(res.is_ok_and(|r| attr(&r, "stage") != "removed"));

    t.now = DELAY + 12;

    assert_ne!(attr(&t.report(2).unwrap(), "stage"), "removed");

    t.jail(2, false);
    t.report(2).unwrap();

    assert_eq!(t.weights(), [5000, 3000, 2000]);
    // 24 s out; the unsighted week in between counts the cap (6 h), as bonded (it was seen bonded).
    assert_eq!(t.served(2), (24, CAP));
    assert!(!t.paused());
}

/// An operator that leaves the set for a block every few days, in one tx each time (self-unbond
/// below the minimum, re-delegate, unjail), is never removed.
#[test]
fn an_operator_flapping_for_a_block_is_never_removed() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    for k in 0..12 {
        t.now = k * 3 * 86_400;
        t.jail(2, true);
        let res = t.report(2).unwrap();
        assert_ne!(attr(&res, "stage"), "removed");

        t.now += 6;
        t.jail(2, false);
        t.report(2).unwrap();
        t.compound();
        if t.jailed_since(2).is_some() {
            t.watch(2, (k + 1) * 3 * 86_400 - 1);
        }
    }

    assert_eq!(t.weights(), [5000, 3000, 2000]);
    assert!(
        !t.paused(),
        "a few seconds served: rebates stay on while it's bonded"
    );
}

/// An honest validator jailed twice for downtime (10 min each), the second time after
/// the delay but before its probation was seen to end, keeps its weight, and its record clears.
#[test]
fn an_honest_double_downtime_is_not_removed() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.now = 600;
    t.jail(2, false);
    t.compound();
    // Jailed again a day and a minute later, before the probation is served.
    t.now = 600 + 86_460;
    t.jail(2, true);
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "out_served_s")),
        ("out".into(), "600".into())
    );

    t.now += 600;
    t.jail(2, false);

    assert_eq!(attr(&t.report(2).unwrap(), "stage"), "probation");
    assert_eq!(t.weights(), [5000, 3000, 2000]);
    assert_eq!(t.served(2), (1_200, CAP));

    // Bonded for the rest of the probation (sighted): cleared.
    let until = t.now + DELAY - CAP;

    t.watch(2, until);

    assert_eq!(attr(&t.report(2).unwrap(), "stage"), "cleared");
    assert_eq!(t.jailed_since(2), None);
}

/// Once a record has served half the delay, rebates stay off even while the validator is back (on
/// probation), so the stretch that ends in a removal is at least half the delay long: a rebate
/// taken while it's bonded is held that long, not a block.
#[test]
fn rebates_are_off_once_half_the_delay_is_served() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.watch(2, DELAY / 2 - 1);
    t.jail(2, false);
    t.report(2).unwrap();

    assert!(!t.paused() && t.burn(500 * ATOM, None).imbalance_rebate > Uint128::zero());

    // Out once more, briefly: now half the delay served.
    t.now = DELAY / 2;
    t.jail(2, true);
    t.report(2).unwrap();
    t.now = DELAY / 2 + 1;
    t.jail(2, false);
    t.report(2).unwrap();

    assert!(t.paused());
    assert_eq!(t.burn(500 * ATOM, None).imbalance_rebate, Uint128::zero());

    // Until its probation clears the record: a delay of bonded time in all (1 s so far).
    t.watch(2, DELAY / 2 + DELAY);

    assert_eq!(attr(&t.report(2).unwrap(), "stage"), "cleared");
    assert!(!t.paused());
}

/// After half the delay out, pushing the validator out for one block a week must not
/// keep the record (and the rebate pause) alive forever: probation is bonded time accumulated,
/// not a stretch that restarts. The record clears after a probation of bonded time, give or
/// take the brief outages.
#[test]
fn one_block_outages_do_not_keep_rebates_paused() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.watch(2, DELAY / 2);
    t.jail(2, false);
    t.report(2).unwrap();

    assert!(t.paused());

    let mut week = 0;

    while t.jailed_since(2).is_some() {
        week += 1;

        assert!(week <= 3, "record still alive after {week} weeks");

        // Bonded for a week (sighted every 6 hours by the reporter's compounding), then out for one block.
        for _ in 0..27 {
            t.now += CAP;
            t.compound();
        }
        if t.jailed_since(2).is_none() {
            break;
        }
        t.now += CAP - 1;
        t.jail(2, true);
        let _ = t.report(2);

        t.now += 6;
        t.jail(2, false);
        let _ = t.report(2);
    }

    assert!(!t.paused(), "rebates back once the probation is served");
    assert_eq!(t.weights(), [5000, 3000, 2000]);
}

/// A reporter outage must not let a short jail count as a long one. Jailed 10 minutes,
/// back unsighted, nobody reports for longer than the delay, then it's out for a block: the
/// unsighted gap counts at most the cap (6 hours on the Hub).
#[test]
fn an_unsighted_gap_counts_at_most_the_cap() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.now = 600;
    t.jail(2, false);
    t.now = DELAY + 3_600;
    t.jail(2, true);
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "out_served_s")),
        ("seen".into(), CAP.to_string())
    );
    assert_eq!(t.weights(), [5000, 3000, 2000]);

    t.now += 6;
    t.jail(2, false);
    t.report(2).unwrap();

    assert_eq!(t.weights(), [5000, 3000, 2000]);

    // Likewise a probation isn't served by an unsighted gap.
    t.now += DELAY;
    let res = t.report(2).unwrap();
    assert_eq!(
        (attr(&res, "stage"), attr(&res, "bonded_served_s")),
        ("seen".into(), CAP.to_string())
    );
}

/// The bonded set (`AllValidators`, every bonded validator) is queried only
/// when it matters: a burn or burn simulation only when it would pay a rebate, `State` only
/// when not already paused, never by `Rate`.
#[test]
fn the_bonded_set_is_queried_only_when_needed() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);
    let calls = |t: &T| t.deps.querier.all_validators.get();
    let count = |t: &mut T, f: &dyn Fn(&mut T)| {
        let before = calls(t);

        f(t);
        calls(t) - before
    };
    let r: RateResponse = t.q(QueryMsg::Rate {});
    assert_eq!(r.supply.u128(), 10_000 * ATOM);
    assert_eq!(
        count(&mut t, &|t| {
            let _ = t.q::<RateResponse>(QueryMsg::Rate {});
        }),
        0
    );
    // A burn from v3 moves away from target: no rebate at stake, no query.
    assert_eq!(
        count(&mut t, &|t| assert!(t
            .burn(100 * ATOM, Some(2))
            .imbalance_rebate
            .is_zero())),
        0
    );

    let burn = |t: &mut T, v: Option<usize>| {
        let holder = t.deps.api.addr_make("holder");
        let env = t.env();
        let msg = ExecuteMsg::Burn {
            recipient: None,
            share_owner: None,
            max_legs: None,
            split: v.map(one_leg),
            min_out: None,
        };

        execute(
            t.deps.as_mut(),
            env,
            message_info(&holder, &[Coin::new(100 * ATOM, denom())]),
            msg,
        )
        .unwrap();
        // The mocked chain doesn't run the response: stand in for its burn and AssertInvariants.
        OP_GUARD.remove(t.deps.as_mut().storage);
        t.supply -= 100 * ATOM;
        t.sync();
    };
    assert_eq!(count(&mut t, &|t| burn(t, Some(2))), 0);
    // The default burn earns a rebate: one query decides it.
    assert_eq!(
        count(&mut t, &|t| assert!(
            t.burn(100 * ATOM, None).imbalance_rebate > Uint128::zero()
        )),
        1
    );
    assert_eq!(count(&mut t, &|t| burn(t, None)), 1);
    assert_eq!(
        count(&mut t, &|t| {
            let _ = t.q::<StateResponse>(QueryMsg::State {});
        }),
        1
    );
    // Mints need it once for the validators they may use.
    assert_eq!(
        count(&mut t, &|t| {
            let _ = t.mint(100 * ATOM, None);
        }),
        1
    );

    // In a cooldown, nothing needs it for the pause.
    ACCOUNTING
        .update(t.deps.as_mut().storage, |mut a| -> StdResult<_> {
            a.rebates_paused_until = Timestamp::from_seconds(T0 + COOLDOWN);
            Ok(a)
        })
        .unwrap();

    assert_eq!(
        count(&mut t, &|t| {
            let _ = t.q::<StateResponse>(QueryMsg::State {});
        }),
        0
    );
    assert_eq!(count(&mut t, &|t| burn(t, None)), 0);
}

/// Rebates are off as soon as a weighted validator is out of the bonded set, before anyone
/// reports it. Otherwise: burn from the over-weight others for a rebate and report in the same
/// tx, wait for the removal, mint back for free.
#[test]
fn rebates_are_off_while_a_validator_is_out_even_unreported() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);
    assert!(t.burn(500 * ATOM, None).imbalance_rebate > Uint128::zero());

    t.jail(2, true);

    assert!(t.paused());

    // The same tx: burn, then report.
    let holder = t.deps.api.addr_make("holder");
    let env = t.env();
    let res = execute(
        t.deps.as_mut(),
        env,
        message_info(&holder, &[Coin::new(500 * ATOM, denom())]),
        ExecuteMsg::Burn {
            recipient: None,
            share_owner: None,
            max_legs: None,
            split: None,
            min_out: None,
        },
    )
    .unwrap();

    OP_GUARD.remove(t.deps.as_mut().storage);

    assert_eq!(attr(&res, "imbalance_rebate"), "0");

    t.report(2).unwrap();
    // Penalties are unchanged, and rebates are back once it's bonded again.
    t.jail(2, false);

    assert!(!t.paused());
    assert!(t.burn(500 * ATOM, None).imbalance_rebate > Uint128::zero());
}

/// A burn leaves through the validators the caller states, bonded or not (a holder may want out
/// of a jailed validator's stake, at the exact price): the contract's own plan drains a removed
/// validator first, and a split through it alone is priced the same once it is jailed.
#[test]
fn a_split_leaves_through_a_validator_out_of_the_bonded_set() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.update_basket(&[(0, 6000), (1, 4000)]).unwrap();
    let names = |m: &BurnSimulation| {
        m.allocation
            .iter()
            .map(|a| a.validator.clone())
            .collect::<Vec<_>>()
    };
    // Removed from the basket's weights, still held: drained first.
    assert_eq!(names(&t.burn(500 * ATOM, None)), vec![V[2].to_string()]);

    let bonded = t.burn(500 * ATOM, Some(2));

    t.jail(2, true);
    let jailed = t.burn(500 * ATOM, Some(2));
    assert_eq!(names(&jailed), vec![V[2].to_string()]);
    assert_eq!(
        (jailed.out, jailed.imbalance_fee),
        (bonded.out, bonded.imbalance_fee)
    );
}

/// An admin edit never shortens a rebate cooldown already running (e.g. set by a removal
/// under a longer `rebate_cooldown_s`).
#[test]
fn update_basket_never_shortens_the_cooldown() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);
    let later = Timestamp::from_seconds(T0 + 10 * COOLDOWN);

    ACCOUNTING
        .update(t.deps.as_mut().storage, |mut a| -> StdResult<_> {
            a.rebates_paused_until = later;
            Ok(a)
        })
        .unwrap();
    t.now = 60;
    t.update_basket(&[(0, 5000), (1, 5000)]).unwrap();
    let s: StateResponse = t.q(QueryMsg::State {});
    assert_eq!(s.rebates_paused_until, later);

    // A later edit still extends it.
    t.now = 10 * COOLDOWN;
    t.update_basket(&W532).unwrap();
    let s: StateResponse = t.q(QueryMsg::State {});
    assert_eq!(
        s.rebates_paused_until,
        Timestamp::from_seconds(T0 + 11 * COOLDOWN)
    );
}

/// With a daily-only reporter, a one-block outage sighted right after the reporter's sighting is credited
/// the gap to the reporter's next one, up to the cap: many such outages are needed to remove it.
#[test]
fn outages_sighted_between_daily_sightings_count_at_most_the_cap() {
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    for day in 0..12 {
        t.now = day * 86_400 + 1;
        t.jail(2, true);
        let res = t.report(2).unwrap();
        assert_ne!(attr(&res, "stage"), "removed", "removed on day {day}");

        t.now += 6;
        t.jail(2, false);
        // The reporter, daily only: next sighting a day later.
        t.now = (day + 1) * 86_400;
        t.compound();
    }

    assert_eq!(t.weights(), [5000, 3000, 2000]);
    assert!(t.served(2).0 <= 12 * CAP);
}

/// The half-delay pause counts the time since the last sighting out (up to the cap,
/// as the next sighting will): back unsighted just short of half the delay served, rebates are
/// still off, so the hold after a rebate is a full half delay, not half minus the cap.
#[test]
fn the_half_delay_pause_counts_the_unsighted_time_out() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.watch(2, DELAY / 2 - CAP / 2);
    t.report(2).unwrap();

    assert_eq!(t.served(2).0, DELAY / 2 - CAP / 2);

    // Back in the set, not sighted yet: the next sighting will credit the gap to the time out.
    t.now = DELAY / 2;
    t.jail(2, false);

    assert!(t.paused());
    assert_eq!(t.burn(500 * ATOM, None).imbalance_rebate, Uint128::zero());

    t.report(2).unwrap();

    assert_eq!(t.served(2).0, DELAY / 2);
    assert!(t.paused());
}

/// A cut of the unbonding time (queued or applied) doesn't shorten an open record: otherwise a
/// record on probation with just under half the delay served could be removed after a short
/// outage, after a rebate taken while the validator was bonded and before minting back for free.
#[test]
fn an_unbonding_cut_does_not_shorten_an_open_record() {
    let mut t = setup(&W532, [5_500 * ATOM, 3_300 * ATOM, 1_200 * ATOM]);

    t.jail(2, true);
    t.report(2).unwrap();
    t.watch(2, DELAY / 2 - 60);
    t.report(2).unwrap();
    t.jail(2, false);
    t.report(2).unwrap();

    assert!(
        !t.paused(),
        "under half the delay served, bonded: rebates on"
    );

    // The cut: a migration halves the unbonding time.
    t.set_params(|p| p.unbonding_time_s = UNBONDING / 2);

    assert!(
        !t.paused(),
        "the record keeps its delay for the half-delay pause too"
    );

    t.now += 3_600;
    t.jail(2, true);
    t.report(2).unwrap();
    t.now += 70;
    let res = t.report(2).unwrap();
    assert_eq!(attr(&res, "stage"), "seen");
    assert_eq!(
        attr(&res, "removable_at"),
        (T0 + t.now + DELAY - (DELAY / 2 + 10)).to_string()
    );
    assert_eq!(t.weights(), [5000, 3000, 2000]);

    // A record opened after the cut runs on the new delay.
    let mut t = setup(&W532, [5_000 * ATOM, 3_000 * ATOM, 2_000 * ATOM]);

    t.set_params(|p| p.unbonding_time_s = UNBONDING / 2);
    t.jail(2, true);
    let res = t.report(2).unwrap();
    assert_eq!(attr(&res, "removable_at"), (T0 + DELAY / 2).to_string());
}

/// At the shortest unbonding time the per-gap cap is at least 1 s, so the
/// clocks still advance.
#[test]
fn the_cap_is_at_least_a_second() {
    let mut p = params();

    p.unbonding_time_s = 60;

    assert_eq!(
        (p.jail_removal_delay_s(), p.jail_unsighted_cap_s()),
        (20, 1)
    );
}
