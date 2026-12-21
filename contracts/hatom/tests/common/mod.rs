//! A mocked chain for the contract's flow tests: it executes the contract's messages the way the
//! chain would (staking with auto-claims, rewards accruing per second on bonded validators,
//! tokenfactory, LSM tokenize/redeem, bank sends, calls to itself, sub-messages, replies),
//! atomically, and serves every query the contract makes.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use cosmwasm_std::testing::{message_info, mock_env, MockApi, MockStorage};
use cosmwasm_std::{
    from_json, to_json_binary, Addr, AnyMsg, BankMsg, Binary, Coin, ContractResult, CosmosMsg,
    Decimal, Decimal256, DistributionMsg, Empty, Env, MsgResponse, Order, OwnedDeps, Querier,
    QuerierResult, QueryRequest, Record, Reply, ReplyOn, Response, StakingMsg, Storage,
    SubMsgResponse, SubMsgResult, SystemError, SystemResult, Timestamp, Uint128, WasmMsg,
};
use hatom::msg::{BasketEntry, ExecuteMsg, ImbalanceParams, InstantiateMsg, Params, QueryMsg};
use hatom::proto;
use prost::Message;

pub const BOND: &str = "uatom";
pub const ATOM: u128 = 1_000_000;
pub const T0: u64 = 1_700_000_000;
/// Pending rewards are kept ×10¹² (the F1 decimals); claims pay the floor.
pub const SCALE: u128 = 1_000_000_000_000;
/// The tokenfactory's denom creation fee (the Hub's).
pub const CREATION_FEE: u128 = 10 * ATOM;
/// The dead shares of every chain here.
pub const DEAD: u128 = ATOM;

/// The contract's storage, shared with the chain's querier.
#[derive(Clone, Default)]
pub struct SharedStorage(pub Rc<RefCell<MockStorage>>);

impl Storage for SharedStorage {
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.0.borrow().get(key)
    }
    fn range<'a>(
        &'a self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> Box<dyn Iterator<Item = Record> + 'a> {
        let all: Vec<Record> = self.0.borrow().range(start, end, order).collect();

        Box::new(all.into_iter())
    }
    fn set(&mut self, key: &[u8], value: &[u8]) {
        self.0.borrow_mut().set(key, value)
    }
    fn remove(&mut self, key: &[u8]) {
        self.0.borrow_mut().remove(key)
    }
}

impl SharedStorage {
    fn dump(&self) -> Vec<Record> {
        self.0
            .borrow()
            .range(None, None, Order::Ascending)
            .collect()
    }
    fn load(&self, records: Vec<Record>) {
        let mut s = self.0.borrow_mut();
        let keys: Vec<Vec<u8>> = s
            .range(None, None, Order::Ascending)
            .map(|(k, _)| k)
            .collect();

        for k in keys {
            s.remove(&k);
        }
        for (k, v) in records {
            s.set(&k, &v);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Val {
    pub bonded: bool,
    pub commission_bps: u32,
}

#[derive(Clone, Default)]
pub struct State {
    pub bank: BTreeMap<(String, String), u128>,
    pub supply: BTreeMap<String, u128>,
    pub delegations: BTreeMap<(String, String), u128>,
    /// Pending rewards ×SCALE.
    pub pending: BTreeMap<(String, String), u128>,
    /// Coins of other denoms in a delegation's pending rewards (anyone can donate them to a
    /// validator's rewards pool): (denom, amount as the chain prints a DecCoin). Never claimed here.
    pub foreign_rewards: BTreeMap<(String, String), Vec<(String, String)>>,
    pub validators: BTreeMap<String, Val>,
    /// The chain refuses the staking module's gRPC `Query/Validator` (an upgrade may take it off the
    /// allow-list).
    pub validator_query_refused: bool,
    /// Queries of one validator answered (gRPC), and of the whole active set, so far.
    pub validator_queries: std::cell::Cell<u32>,
    pub refused_queries: std::cell::Cell<u32>,
    pub set_queries: std::cell::Cell<u32>,
    /// The chain refuses `MsgTokenizeShares` (x/liquid gone, or a liquid cap full).
    pub tokenize_down: bool,
    /// Added to every delegation the contract makes, beyond the amount it sends: a chain whose
    /// delegation differs from what the contract books.
    pub delegate_skew: i128,
    /// Burned from the contract's own balance by every `MsgBurn` it sends, beyond the amount: a
    /// supply that falls inside an operation more than its books.
    pub burn_skew: u128,
    /// Added to the contract's delegation by every LSM redeem, beyond the reply's amount: its part
    /// of the fraction of a unit the redeem's unbond leaves in a validator whose tokens/shares
    /// ratio is not 1 (up to 1 on a real chain).
    pub redeem_dust: u128,
    pub share_seq: u64,
    /// Each tokenize-share record's owner, by its share denom (`tokenized_share_owner`).
    pub share_owners: BTreeMap<String, String>,
    /// Denoms created on the tokenfactory: denom → admin.
    pub denoms: BTreeMap<String, String>,
    pub metadata: BTreeMap<String, proto::Metadata>,
    pub token: String,
    pub now: u64,
    /// Gross reward per staked token per second, ×SCALE (before commission).
    pub rate: u128,
    /// The attributes of every call and reply of the tx so far, in order (the chain's events).
    pub log: Vec<cosmwasm_std::Attribute>,
    /// Every message dispatched, as "<from> <kind>" (the chain's message log).
    pub msg_log: Vec<String>,
}

impl State {
    pub fn bal(&self, a: &str, d: &str) -> u128 {
        self.bank
            .get(&(a.to_string(), d.to_string()))
            .copied()
            .unwrap_or(0)
    }
    fn add(&mut self, a: &str, d: &str, x: u128) {
        *self.bank.entry((a.to_string(), d.to_string())).or_default() += x;
    }
    fn sub(&mut self, a: &str, d: &str, x: u128) -> Result<(), String> {
        let b = self.bank.entry((a.to_string(), d.to_string())).or_default();

        if *b < x {
            return Err(format!("{a} has {b} {d}, needs {x}"));
        }
        *b -= x;
        Ok(())
    }
    pub fn delegation(&self, d: &str, v: &str) -> u128 {
        self.delegations
            .get(&(d.to_string(), v.to_string()))
            .copied()
            .unwrap_or(0)
    }
    /// The chain's pending rewards of a delegation (floored), what a claim would pay.
    pub fn pending_of(&self, d: &str, v: &str) -> u128 {
        self.pending
            .get(&(d.to_string(), v.to_string()))
            .copied()
            .unwrap_or(0)
            / SCALE
    }
    /// Auto-claim: pay the floor of the pending to the delegator; the fraction is lost.
    fn claim(&mut self, d: &str, v: &str) -> u128 {
        let p = self
            .pending
            .remove(&(d.to_string(), v.to_string()))
            .unwrap_or(0)
            / SCALE;

        self.add(d, BOND, p);
        p
    }
}

pub struct ChainQuerier {
    pub st: Rc<RefCell<State>>,
}

fn ok(b: Binary) -> QuerierResult {
    SystemResult::Ok(ContractResult::Ok(b))
}

fn err(e: impl ToString) -> QuerierResult {
    SystemResult::Ok(ContractResult::Err(e.to_string()))
}

fn env_of(now: u64, contract: &str) -> Env {
    let mut e = mock_env();

    e.block.time = Timestamp::from_seconds(T0 + now);
    e.block.height = 1_000 + now / 6;
    e.contract.address = Addr::unchecked(contract);
    e
}

impl Querier for ChainQuerier {
    fn raw_query(&self, bin: &[u8]) -> QuerierResult {
        let req: QueryRequest<Empty> = match from_json(bin) {
            Ok(r) => r,
            Err(e) => {
                return SystemResult::Err(SystemError::InvalidRequest {
                    error: e.to_string(),
                    request: bin.into(),
                })
            }
        };
        let s = self.st.borrow();
        let json = |v: serde_json::Value| ok(Binary::new(serde_json::to_vec(&v).unwrap()));

        match req {
            QueryRequest::Bank(cosmwasm_std::BankQuery::Balance { address, denom }) => json(
                serde_json::json!({"amount": {"denom": denom, "amount": s.bal(&address, &denom).to_string()}}),
            ),
            QueryRequest::Bank(cosmwasm_std::BankQuery::Supply { denom }) => json(
                serde_json::json!({"amount": {"denom": denom, "amount": s.supply.get(&denom).copied().unwrap_or(0).to_string()}}),
            ),
            QueryRequest::Staking(cosmwasm_std::StakingQuery::BondedDenom {}) => {
                json(serde_json::json!({"denom": BOND}))
            }
            // The staking module's `Query/Validator`, as gaia ≥ v27.6 serves it to contracts.
            QueryRequest::Grpc(q) if q.path == hatom::active_set::VALIDATOR_PATH => {
                if s.validator_query_refused {
                    s.refused_queries.set(s.refused_queries.get() + 1);
                    return hatom::active_set::testing::refused(&q.path);
                }
                s.validator_queries.set(s.validator_queries.get() + 1);
                use hatom::active_set::testing::{serve, BONDED, UNBONDING};
                serve(&q, |a| {
                    s.validators.get(a).map(|v| {
                        (
                            if v.bonded { BONDED } else { UNBONDING },
                            Decimal::bps(v.commission_bps as u64),
                        )
                    })
                })
            }
            // The fallback after a refusal: the whole bonded set.
            QueryRequest::Staking(cosmwasm_std::StakingQuery::AllValidators {}) => {
                s.set_queries.set(s.set_queries.get() + 1);
                let vals: Vec<_> = s
                    .validators
                    .iter()
                    .filter(|(_, v)| v.bonded)
                    .map(|(a, v)| {
                        serde_json::json!({"address": a, "commission": Decimal::bps(v.commission_bps as u64).to_string(),
                            "max_commission": "0.2", "max_change_rate": "0.01"})
                    })
                    .collect();

                json(serde_json::json!({ "validators": vals }))
            }
            QueryRequest::Staking(cosmwasm_std::StakingQuery::AllDelegations { delegator }) => {
                let ds: Vec<_> = s
                    .delegations
                    .iter()
                    .filter(|((d, _), x)| *d == delegator && **x > 0)
                    .map(|((d, v), x)| serde_json::json!({"delegator": d, "validator": v, "amount": {"denom": BOND, "amount": x.to_string()}}))
                    .collect();

                json(serde_json::json!({ "delegations": ds }))
            }
            QueryRequest::Distribution(
                cosmwasm_std::DistributionQuery::DelegationTotalRewards { delegator_address },
            ) => {
                let rs: Vec<_> = s
                    .delegations
                    .keys()
                    .filter(|(d, _)| *d == delegator_address)
                    .map(|(d, v)| {
                        let p = s.pending.get(&(d.clone(), v.clone())).copied().unwrap_or(0);
                        let dec = Decimal256::from_ratio(p, SCALE);
                        let mut reward =
                            vec![serde_json::json!({"denom": BOND, "amount": dec.to_string()})];
                        for (denom, amount) in s
                            .foreign_rewards
                            .get(&(d.clone(), v.clone()))
                            .into_iter()
                            .flatten()
                        {
                            reward.push(serde_json::json!({"denom": denom, "amount": amount}));
                        }

                        serde_json::json!({"validator_address": v, "reward": reward})
                    })
                    .collect();

                json(serde_json::json!({ "rewards": rs, "total": [] }))
            }
            _ => err(format!("unsupported query {req:?}")),
        }
    }
}

pub struct Chain {
    /// The contract's: `deps.storage` is its storage.
    pub deps: OwnedDeps<SharedStorage, MockApi, ChainQuerier, Empty>,
    pub st: Rc<RefCell<State>>,
    pub me: Addr,
    pub admin: Addr,
    pub operator: Addr,
    pub fee_recipient: Addr,
    pub denom: String,
    pub validators: Vec<String>,
}

/// The Hub's settings, as the tests use them (a rebate cooldown of an hour).
pub fn params() -> Params {
    Params {
        max_validator_commission: Decimal::percent(20),
        max_basket_size: None,
        imbalance: ImbalanceParams {
            lambda: Decimal256::percent(10),
            max_fee_bps: 500,
            max_rebate_bps: 100,
            budget_cap_bps: 100,
        },
        rebate_cooldown_s: 3_600,
        unbonding_time_s: 21 * 86_400,
        release_floor_s: 12_600,
        default_legs: 4,
        max_legs: 50,
    }
}

pub fn basket(weights: &[u32]) -> Vec<BasketEntry> {
    weights
        .iter()
        .enumerate()
        .filter(|(_, &w)| w > 0)
        .map(|(i, &w)| BasketEntry {
            validator: val(i),
            weight_bps: w,
        })
        .collect()
}

/// The split of a burn whose whole payout leaves through validator `i`.
pub fn one_leg(i: usize) -> Vec<BasketEntry> {
    vec![BasketEntry {
        validator: val(i),
        weight_bps: 10_000,
    }]
}

/// The LST's denom on every chain here.
pub fn lst_denom() -> String {
    format!("factory/{}/hatom", mock_env().contract.address)
}

pub fn val(i: usize) -> String {
    format!("cosmosvaloper1v{i:03}")
}

pub type ExecResult = Result<Response, String>;

impl Chain {
    /// A chain with `n` bonded validators (5% commission) and the contract instantiated over
    /// `weights` (validator `i` at `weights[i]`; 0: not in the basket), a fee of 10%, and the dead
    /// shares delegated.
    pub fn new(n: usize, weights: &[u32]) -> Chain {
        Self::with(n, |m| m.basket = basket(weights))
    }

    /// The same, with the instantiate message changed by `f`.
    pub fn with(n: usize, f: impl FnOnce(&mut InstantiateMsg)) -> Chain {
        let mut c = Self::bare(n);
        let mut msg = c.instantiate_msg();

        f(&mut msg);
        let admin = c.admin.clone();

        c.instantiate(
            &admin,
            &[Coin::new(CREATION_FEE + msg.initial_deposit.u128(), BOND)],
            msg,
        )
        .unwrap();
        c
    }

    /// The chain, with no contract yet.
    pub fn bare(n: usize) -> Chain {
        let api = MockApi::default();
        let me = mock_env().contract.address;
        let mut st = State {
            token: me.to_string(),
            now: 0,
            rate: SCALE / 1_000_000_000 * 5,
            ..Default::default()
        };
        let validators: Vec<String> = (0..n).map(val).collect();

        for v in &validators {
            st.validators.insert(
                v.clone(),
                Val {
                    bonded: true,
                    commission_bps: 500,
                },
            );
        }
        let st = Rc::new(RefCell::new(st));
        let querier = ChainQuerier { st: st.clone() };
        let deps = OwnedDeps {
            storage: SharedStorage::default(),
            api,
            querier,
            custom_query_type: Default::default(),
        };
        let admin = deps.api.addr_make("admin");
        let operator = deps.api.addr_make("operator");
        let fee_recipient = deps.api.addr_make("fee_recipient");
        let denom = format!("factory/{me}/hatom");

        Chain {
            deps,
            st,
            me,
            admin,
            operator,
            fee_recipient,
            denom,
            validators,
        }
    }

    pub fn instantiate_msg(&self) -> InstantiateMsg {
        InstantiateMsg {
            admin: self.admin.to_string(),
            subdenom: "hatom".into(),
            name: "Staked ATOM".into(),
            symbol: "hATOM".into(),
            description: "Liquid staked ATOM".into(),
            basket: basket(&vec![
                10_000 / self.validators.len() as u32;
                self.validators.len()
            ]),
            fee_bps: 1_000,
            fee_recipient: self.fee_recipient.to_string(),
            operators: vec![self.operator.to_string()],
            params: params(),
            initial_deposit: Uint128::new(DEAD),
        }
    }

    /// Instantiate as `sender` with `funds` (given to it first), atomically.
    pub fn instantiate(
        &mut self,
        sender: &Addr,
        funds: &[Coin],
        msg: InstantiateMsg,
    ) -> ExecResult {
        for c in funds {
            self.give(sender, &c.denom, c.amount.u128());
        }
        let saved = self.snapshot();
        let r = (|| {
            {
                let mut s = self.st.borrow_mut();

                for c in funds {
                    s.sub(sender.as_str(), &c.denom, c.amount.u128())?;
                    s.add(self.me.as_str(), &c.denom, c.amount.u128());
                }
            }
            let env = self.env();
            let res = hatom::contract::instantiate(
                self.deps.as_mut(),
                env,
                message_info(sender, funds),
                msg,
            )
            .map_err(|e| e.to_string())?;

            self.process(&res)?;
            Ok(res)
        })();

        if r.is_err() {
            self.restore(saved);
        }
        r
    }

    pub fn env(&self) -> Env {
        env_of(self.st.borrow().now, self.me.as_str())
    }

    pub fn addr(&self, s: &str) -> Addr {
        self.deps.api.addr_make(s)
    }

    pub fn give(&mut self, who: &Addr, denom: &str, amount: u128) {
        self.st.borrow_mut().add(who.as_str(), denom, amount);
        if denom == BOND {
            return;
        }
        *self.st.borrow_mut().supply.entry(denom.into()).or_default() += amount;
    }

    pub fn bal(&self, who: &Addr, denom: &str) -> u128 {
        self.st.borrow().bal(who.as_str(), denom)
    }

    /// `amount` of `who`'s LST is burned outside the contract.
    pub fn outside_burn(&mut self, who: &Addr, amount: u128) {
        let denom = self.denom.clone();
        let mut s = self.st.borrow_mut();

        s.sub(who.as_str(), &denom, amount).unwrap();
        *s.supply.get_mut(&denom).unwrap() -= amount;
    }

    /// Advance time: bonded validators' delegations earn `rate` per token per second, less
    /// commission.
    pub fn advance(&mut self, secs: u64) {
        let mut s = self.st.borrow_mut();

        s.now += secs;
        let rate = s.rate;
        let keys: Vec<(String, String)> = s.delegations.keys().cloned().collect();

        for (d, v) in keys {
            let Some(val) = s.validators.get(&v).cloned().filter(|val| val.bonded) else {
                continue;
            };
            let x = s.delegation(&d, &v);
            let gross = x * rate * secs as u128;
            let net = gross - gross * val.commission_bps as u128 / 10_000;

            *s.pending.entry((d, v)).or_default() += net;
        }
    }

    pub fn set_commission(&mut self, v: usize, bps: u32) {
        self.st
            .borrow_mut()
            .validators
            .get_mut(&val(v))
            .unwrap()
            .commission_bps = bps;
    }

    pub fn set_bonded(&mut self, v: usize, bonded: bool) {
        self.st
            .borrow_mut()
            .validators
            .get_mut(&val(v))
            .unwrap()
            .bonded = bonded;
    }

    /// Slash every delegation to validator `v` by `bps`.
    pub fn slash(&mut self, v: usize, bps: u128) {
        let mut s = self.st.borrow_mut();
        let keys: Vec<(String, String)> = s
            .delegations
            .keys()
            .filter(|(_, x)| *x == val(v))
            .cloned()
            .collect();

        for k in keys {
            let d = s.delegations.get_mut(&k).unwrap();

            *d -= *d * bps / 10_000;
        }
    }

    /// Add `x` to the contract's delegation to validator `v`: its share of the rounding dust
    /// other delegators' unbonds, tokenizes and redelegations leave on a validator whose
    /// tokens/shares ratio is not 1.
    pub fn dust(&mut self, v: usize, x: u128) {
        let me = self.me.to_string();

        *self
            .st
            .borrow_mut()
            .delegations
            .entry((me, val(v)))
            .or_default() += x;
    }

    pub fn q<R: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> R {
        self.try_q(msg).unwrap()
    }

    pub fn try_q<R: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> Result<R, String> {
        hatom::contract::query(self.deps.as_ref(), self.env(), msg)
            .map(|b| from_json(b).unwrap())
            .map_err(|e| e.to_string())
    }

    pub fn snapshot(&self) -> (State, Vec<Record>) {
        (self.st.borrow().clone(), self.deps.storage.dump())
    }

    pub fn restore(&mut self, (st, core): (State, Vec<Record>)) {
        // The chain's message log survives (a failed sub-message was still attempted), and the
        // count of the queries a reverted operation made.
        let log = std::mem::take(&mut self.st.borrow_mut().msg_log);
        let asked = {
            let s = self.st.borrow();

            (
                s.validator_queries.clone(),
                s.refused_queries.clone(),
                s.set_queries.clone(),
            )
        };

        *self.st.borrow_mut() = st;
        let mut s = self.st.borrow_mut();

        s.msg_log = log;
        (s.validator_queries, s.refused_queries, s.set_queries) = asked;
        self.deps.storage.load(core);
    }

    /// Execute a message on the contract as `sender` with `funds`, and everything it dispatches,
    /// atomically (any failure reverts the chain state and the contract's storage).
    pub fn exec(&mut self, sender: &Addr, funds: &[Coin], msg: ExecuteMsg) -> ExecResult {
        self.st.borrow_mut().log.clear();
        self.st.borrow_mut().msg_log.clear();
        let saved = self.snapshot();
        let r = self.call(sender, funds, &to_json_binary(&msg).unwrap());

        if r.is_err() {
            self.restore(saved);
        }
        // Every call's and reply's attributes, the tx's own first.
        r.map(|mut res| {
            res.attributes = std::mem::take(&mut self.st.borrow_mut().log);
            res
        })
    }

    /// One contract call: its funds moved, its entry point, then everything it dispatches.
    fn call(&mut self, sender: &Addr, funds: &[Coin], msg: &Binary) -> ExecResult {
        {
            let mut s = self.st.borrow_mut();

            for c in funds {
                s.sub(sender.as_str(), &c.denom, c.amount.u128())?;
                s.add(self.me.as_str(), &c.denom, c.amount.u128());
            }
        }
        let env = self.env();
        let info = message_info(sender, funds);
        let m: ExecuteMsg = from_json(msg).map_err(|e| e.to_string())?;
        let mut res = hatom::contract::execute(self.deps.as_mut(), env, info, m)
            .map_err(|e| e.to_string())?;

        self.st
            .borrow_mut()
            .log
            .extend(res.attributes.iter().cloned());
        if let Some(d) = self.process(&res)? {
            res.data = Some(d);
        }
        Ok(res)
    }

    /// Run a response's messages in order. A sub-message that fails is rolled back alone and
    /// replied to when it asks for it; otherwise the failure fails the caller. Returns the data a
    /// reply set, if any (it replaces the response's).
    fn process(&mut self, res: &Response) -> Result<Option<Binary>, String> {
        let mut data = None;

        for sub in &res.messages {
            let catches = matches!(sub.reply_on, ReplyOn::Error | ReplyOn::Always);
            let saved = catches.then(|| self.snapshot());
            let result = match self.dispatch(&sub.msg) {
                Ok(out) => {
                    if !matches!(sub.reply_on, ReplyOn::Success | ReplyOn::Always) {
                        continue;
                    }
                    SubMsgResult::Ok(
                        #[allow(deprecated)]
                        SubMsgResponse {
                            events: vec![],
                            data: None,
                            msg_responses: out,
                        },
                    )
                }
                Err(e) if catches => {
                    self.restore(saved.unwrap());
                    SubMsgResult::Err(e)
                }
                Err(e) => return Err(e),
            };
            #[allow(deprecated)]
            let r = Reply {
                id: sub.id,
                payload: sub.payload.clone(),
                gas_used: 0,
                result,
            };
            let env = self.env();
            let rr =
                hatom::contract::reply(self.deps.as_mut(), env, r).map_err(|e| e.to_string())?;

            self.st
                .borrow_mut()
                .log
                .extend(rr.attributes.iter().cloned());
            if let Some(d) = self.process(&rr)?.or(rr.data.clone()) {
                data = Some(d);
            }
        }
        Ok(data)
    }

    fn dispatch(&mut self, msg: &CosmosMsg) -> Result<Vec<MsgResponse>, String> {
        let me = self.me.to_string();
        let kind = match msg {
            CosmosMsg::Bank(_) => "bank".to_string(),
            CosmosMsg::Staking(_) => "staking".to_string(),
            CosmosMsg::Distribution(_) => "distribution".to_string(),
            CosmosMsg::Any(AnyMsg { type_url, .. }) => type_url.clone(),
            CosmosMsg::Wasm(WasmMsg::Execute { msg, .. }) => {
                let v: serde_json::Value = serde_json::from_slice(msg).unwrap_or_default();

                format!(
                    "wasm {}",
                    v.as_object()
                        .and_then(|o| o.keys().next().cloned())
                        .unwrap_or_default()
                )
            }
            m => format!("{m:?}"),
        };

        self.st.borrow_mut().msg_log.push(format!("{me} {kind}"));
        match msg {
            CosmosMsg::Bank(BankMsg::Send { to_address, amount }) => {
                let mut s = self.st.borrow_mut();

                for c in amount {
                    s.sub(&me, &c.denom, c.amount.u128())?;
                    s.add(to_address, &c.denom, c.amount.u128());
                }
                Ok(vec![])
            }
            CosmosMsg::Staking(StakingMsg::Delegate { validator, amount }) => {
                let mut s = self.st.borrow_mut();

                if !s.validators.contains_key(validator) {
                    return Err(format!("no validator {validator}"));
                }
                s.claim(&me, validator);
                s.sub(&me, BOND, amount.amount.u128())?;
                let skew = s.delegate_skew;
                let d = s
                    .delegations
                    .entry((me.clone(), validator.clone()))
                    .or_default();

                *d = (*d as i128 + amount.amount.u128() as i128 + skew) as u128;
                Ok(vec![])
            }
            CosmosMsg::Distribution(DistributionMsg::WithdrawDelegatorReward { validator }) => {
                self.st.borrow_mut().claim(&me, validator);
                Ok(vec![])
            }
            CosmosMsg::Any(AnyMsg { type_url, value }) => self.dispatch_any(&me, type_url, value),
            CosmosMsg::Wasm(WasmMsg::Execute {
                contract_addr,
                msg,
                funds,
            }) if *contract_addr == me => {
                let sender = self.me.clone();

                self.call(&sender, funds, msg)?;
                Ok(vec![])
            }
            m => Err(format!("unsupported message {m:?}")),
        }
    }

    fn dispatch_any(
        &mut self,
        me: &str,
        type_url: &str,
        value: &Binary,
    ) -> Result<Vec<MsgResponse>, String> {
        let me = me.to_string();
        let name = type_url.rsplit('.').next().unwrap();
        let mut s = self.st.borrow_mut();
        let admin_of = |s: &State, denom: &str| s.denoms.get(denom).cloned();

        match name {
            "MsgCreateDenom" => {
                let m =
                    proto::MsgCreateDenom::decode(value.as_slice()).map_err(|e| e.to_string())?;
                let denom = format!("factory/{}/{}", m.sender, m.subdenom);

                if s.denoms.contains_key(&denom) {
                    return Err("denom exists".into());
                }
                s.sub(&m.sender, BOND, CREATION_FEE)?;
                s.denoms.insert(denom, m.sender);
                Ok(vec![])
            }
            "MsgSetDenomMetadata" => {
                let m = proto::MsgSetDenomMetadata::decode(value.as_slice())
                    .map_err(|e| e.to_string())?;
                let md = m.metadata.unwrap();

                if admin_of(&s, &md.base).as_deref() != Some(m.sender.as_str()) {
                    return Err("unauthorized metadata".into());
                }
                s.metadata.insert(md.base.clone(), md);
                Ok(vec![])
            }
            "MsgMint" => {
                let m = proto::MsgMint::decode(value.as_slice()).map_err(|e| e.to_string())?;
                let c = m.amount.unwrap();

                if admin_of(&s, &c.denom).as_deref() != Some(m.sender.as_str()) {
                    return Err("unauthorized mint".into());
                }
                let x: u128 = c.amount.parse().unwrap();

                if x == 0 {
                    return Err("mint of 0".into());
                }
                s.add(&m.mint_to_address, &c.denom, x);
                *s.supply.entry(c.denom).or_default() += x;
                Ok(vec![])
            }
            "MsgBurn" => {
                let m = proto::MsgBurn::decode(value.as_slice()).map_err(|e| e.to_string())?;
                let c = m.amount.unwrap();
                let x: u128 = c.amount.parse::<u128>().unwrap() + s.burn_skew;

                s.sub(&me, &c.denom, x)?;
                *s.supply.get_mut(&c.denom).unwrap() -= x;
                Ok(vec![])
            }
            "MsgTokenizeShares" => {
                if s.tokenize_down {
                    return Err("codespace: sdk, code: 6".into());
                }
                let m = proto::MsgTokenizeShares::decode(value.as_slice())
                    .map_err(|e| e.to_string())?;
                let x: u128 = m.amount.unwrap().amount.parse().unwrap();

                s.claim(&me, &m.validator_address);
                let d = s
                    .delegations
                    .entry((me.clone(), m.validator_address.clone()))
                    .or_default();

                *d = d.checked_sub(x).ok_or("tokenize more than delegated")?;
                s.share_seq += 1;
                let denom = format!("{}/{}", m.validator_address, s.share_seq);

                // The share tokens go to the delegator; `tokenized_share_owner` owns the record.
                s.add(&m.delegator_address, &denom, x);
                s.share_owners
                    .insert(denom.clone(), m.tokenized_share_owner);
                let resp = proto::MsgTokenizeSharesResponse {
                    amount: Some(proto::Coin {
                        denom,
                        amount: x.to_string(),
                    }),
                };

                Ok(vec![MsgResponse {
                    type_url: format!("{type_url}Response"),
                    value: Binary::new(resp.encode_to_vec()),
                }])
            }
            "MsgRedeemTokensForShares" => {
                let m = proto::MsgRedeemTokensForShares::decode(value.as_slice())
                    .map_err(|e| e.to_string())?;
                let c = m.amount.unwrap();
                let x: u128 = c.amount.parse().unwrap();
                let (v, _) = c.denom.split_once('/').unwrap();

                s.sub(&me, &c.denom, x)?;
                s.claim(&me, v);
                let dust = s.redeem_dust;
                *s.delegations
                    .entry((me.clone(), v.to_string()))
                    .or_default() += x + dust;
                let resp = proto::MsgRedeemTokensForSharesResponse {
                    amount: Some(proto::Coin {
                        denom: BOND.into(),
                        amount: x.to_string(),
                    }),
                };

                Ok(vec![MsgResponse {
                    type_url: format!("{type_url}Response"),
                    value: Binary::new(resp.encode_to_vec()),
                }])
            }
            n => Err(format!("unsupported Any {n}")),
        }
    }

    // ---- helpers ----

    pub fn mint(&mut self, who: &Addr, amount: u128, validator: Option<usize>) -> ExecResult {
        self.give(who, BOND, amount);
        self.exec(
            who,
            &[Coin::new(amount, BOND)],
            ExecuteMsg::MintFromNative {
                validator: validator.map(val),
                recipient: None,
                max_legs: None,
                min_out: None,
            },
        )
    }

    /// A burn by the contract's default plan, or the whole payout through `validator` (a split of
    /// one leg).
    pub fn burn(&mut self, who: &Addr, lsd: u128, validator: Option<usize>) -> ExecResult {
        let denom = self.denom.clone();

        self.exec(
            who,
            &[Coin::new(lsd, denom)],
            ExecuteMsg::Burn {
                recipient: None,
                share_owner: None,
                max_legs: None,
                split: validator.map(one_leg),
                min_out: None,
            },
        )
    }

    pub fn compound(&mut self) -> ExecResult {
        let bot = self.addr("bot");

        self.exec(&bot, &[], ExecuteMsg::Compound {})
    }

    /// An admin message.
    pub fn admin(&mut self, msg: ExecuteMsg) -> ExecResult {
        let a = self.q::<hatom::state::Config>(QueryMsg::Config {}).admin;

        self.exec(&a, &[], msg)
    }

    /// The settings as a migration would change them.
    pub fn set_params(&mut self, f: impl FnOnce(&mut Params)) {
        let mut cfg = hatom::state::CONFIG.load(&self.deps.storage).unwrap();

        f(&mut cfg.params);
        hatom::state::CONFIG
            .save(&mut self.deps.storage, &cfg)
            .unwrap();
    }

    pub fn state(&self) -> hatom::msg::StateResponse {
        self.q(QueryMsg::State {})
    }

    pub fn rate(&self) -> Decimal256 {
        self.state().exchange_rate
    }

    pub fn lst(&self, who: &Addr) -> u128 {
        self.bal(who, &self.denom.clone())
    }

    /// The supply is the contract's books, and the dead shares are its own.
    pub fn check_invariants(&self) {
        let s = self.state();
        assert_eq!(
            s.supply.u128(),
            self.st
                .borrow()
                .supply
                .get(&self.denom)
                .copied()
                .unwrap_or(0)
        );
        assert_eq!(s.supply, s.minted - s.burned);
        assert!(
            self.lst(&self.me) >= DEAD,
            "the dead shares left the contract"
        );
    }
}

pub fn attr(res: &Response, key: &str) -> String {
    res.attributes
        .iter()
        .find(|a| a.key == key)
        .map(|a| a.value.clone())
        .unwrap_or_else(|| panic!("no attribute {key}"))
}
