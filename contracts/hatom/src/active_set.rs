//! The chain's active (bonded) set, as the contract reads it: `ActiveSet::ask`, the one function
//! that asks the chain which validators are bonded and at what commission. Every reader (the
//! mints, the LSM deposit, Compound, the rebate pause, `State`, the simulations, `ReportJailed`, a
//! basket's validation) calls it with the validators it cares about (`active_set`: in one go) and
//! gets the same answer type back. Which query ran is this module's alone: no caller knows, and
//! none issues either query itself (`tests::one_reader_of_the_active_set` scans the sources for
//! it).

use cosmwasm_std::{
    to_json_vec, Binary, ContractResult, Decimal, Empty, GrpcQuery, QuerierWrapper, QueryRequest,
    StdError, StdResult, SystemError, SystemResult, Uint128, Validator,
};

use crate::valuation::Snapshot;

/// The staking module's query of one validator's record, by gRPC. The Hub allows it to contracts
/// since gaia v27.6 (its wasm module's gRPC accept-list).
pub const VALIDATOR_PATH: &str = "/cosmos.staking.v1beta1.Query/Validator";

/// `BOND_STATUS_BONDED` (`cosmos.staking.v1beta1.BondStatus`).
const BONDED: u64 = 3;

/// An operation's reading of the chain's active set: asked once (`active_set`), or again for more
/// validators (`ReportJailed`: the reported one, then the basket's when it is back in the set).
pub struct ActiveSet<'a> {
    querier: QuerierWrapper<'a>,
    /// The chain is asked about each validator alone (until it refuses).
    single: bool,
    /// The whole set, once it was read: never read twice.
    set: Option<Vec<Validator>>,
}

impl<'a> ActiveSet<'a> {
    /// A reading that asks the chain about each validator alone, until the chain refuses the path.
    pub fn new(querier: &QuerierWrapper<'a>) -> Self {
        ActiveSet {
            querier: *querier,
            single: true,
            set: None,
        }
    }

    /// For each of `validators`, in order: `Some(its commission rate)` when it is in the chain's
    /// active set (status BONDED, exactly the members of the native `AllValidators` answer), `None`
    /// when it is not: jailed, unbonding, unbonded, tombstoned, or not a validator at all.
    ///
    /// The chain lets contracts ask about one validator (`VALIDATOR_PATH`), so each of
    /// `validators` is asked alone, at a gas cost independent of the size of the active set,
    /// instead of reading the whole set, which costs gas per bonded validator.
    ///
    /// The whole set is the fallback, here and nowhere else: when the chain refuses the query path
    /// (`SystemError::UnsupportedRequest`: a chain upgrade may take the path off its accept-list), so
    /// no operation, an exit's rebate check included, breaks on a chain upgrade. The refusal is the
    /// node binary's answer to the path, the same on every node and whatever the validator asked
    /// about; no contract's code runs in the query, so none can cause or forge it. The loop stops
    /// at the first refusal, and the reading asks no validator alone again: one refused query, then
    /// the set, read once. Nothing else falls back:
    /// - the staking module's own error (no such validator, a malformed address) is an answer
    ///   about that validator: `None`, as the set has no such member;
    /// - an answer that is not a validator record (truncated, a field of another type) is an error;
    /// - any other failure of the query is an error, as a failed `AllValidators` is.
    pub fn ask(&mut self, validators: &[String]) -> StdResult<Vec<Option<Decimal>>> {
        if self.single {
            if let Some(found) = ask_each(&self.querier, validators)? {
                return Ok(found);
            }
            self.single = false;
        }

        let set = match &mut self.set {
            Some(set) => set,
            none => none.insert(self.querier.query_all_validators()?),
        };

        Ok(validators
            .iter()
            .map(|v| set.iter().find(|x| x.address == *v).map(|x| x.commission))
            .collect())
    }
}

/// `ActiveSet::ask`, for an operation that asks once.
pub fn active_set(
    querier: &QuerierWrapper,
    validators: &[String],
) -> StdResult<Vec<Option<Decimal>>> {
    ActiveSet::new(querier).ask(validators)
}

/// Which basket validators are bonded and at or under the commission `max`: where a mint, an LSM
/// deposit or Compound may add stake, and what the rebate pause reads (rebates are off while a
/// weighted validator is not mintable: `quote::rebates_paused`). Compute it once per operation.
pub fn mintable_mask(
    querier: &QuerierWrapper,
    snap: &Snapshot,
    max: Decimal,
) -> StdResult<Vec<bool>> {
    Ok(masks(querier, snap, max)?.1)
}

/// From one reading of the active set: the bonded mask, for the jail clocks (a validator above the
/// commission maximum is bonded: it opens no jail record), and the mintable one (`mintable_mask`).
pub fn masks(
    querier: &QuerierWrapper,
    snap: &Snapshot,
    max: Decimal,
) -> StdResult<(Vec<bool>, Vec<bool>)> {
    Ok(active_set(querier, &snap.validators)?
        .into_iter()
        .map(|c| (c.is_some(), c.is_some_and(|c| c <= max)))
        .unzip())
}

/// One `VALIDATOR_PATH` query per validator. `None`: the chain refused the path (`ActiveSet::ask`
/// then reads the set).
fn ask_each(
    querier: &QuerierWrapper,
    validators: &[String],
) -> StdResult<Option<Vec<Option<Decimal>>>> {
    let mut found = Vec::with_capacity(validators.len());
    for v in validators {
        // `QueryValidatorRequest { validator_addr = 1 }`.
        let mut data = vec![0x0a];
        let mut len = v.len();
        while len >= 0x80 {
            data.push(len as u8 | 0x80);
            len >>= 7;
        }
        data.push(len as u8);
        data.extend_from_slice(v.as_bytes());

        let request = to_json_vec(&QueryRequest::<Empty>::Grpc(GrpcQuery {
            path: VALIDATOR_PATH.into(),
            data: Binary::new(data),
        }))?;

        found.push(match querier.raw_query(&request) {
            SystemResult::Ok(ContractResult::Ok(answer)) => read_validator(&answer, v)?,
            SystemResult::Ok(ContractResult::Err(_)) => None,
            SystemResult::Err(SystemError::UnsupportedRequest { .. }) => return Ok(None),
            SystemResult::Err(e) => {
                return Err(StdError::generic_err(format!("Querier system error: {e}")))
            }
        });
    }

    Ok(Some(found))
}

/// `QueryValidatorResponse { Validator validator = 1 }`, of which `operator_address` (1), `jailed`
/// (3), `status` (4) and `commission` (10) → `commission_rates` (1) → `rate` (1: a `LegacyDec`, its
/// 18-decimal integer in digits) are read: the commission when the record is BONDED, not jailed
/// and `asked`'s own, else `None`. A record with no readable rate is `None` too: never bonded by
/// default.
/// - Jailed: in the block of a jail the record is still BONDED (the slashing module jails at the
///   block's start, the staking module moves the status at its end) while the whole set, read
///   from the power index, no longer has the validator: the check keeps the two the same there.
/// - `asked`'s own: the chain decodes the address it is asked about (an all-uppercase bech32
///   spelling names the same validator) but spells every address its own way, in the whole set
///   and in the contract's delegations. A name it would not spell back is not in the set, as the
///   whole set's string comparison says.
fn read_validator(answer: &[u8], asked: &str) -> StdResult<Option<Decimal>> {
    use prost::Message;

    let Some(v) = wire::QueryValidatorResponse::decode(answer)
        .map_err(|_| malformed())?
        .validator
    else {
        return Ok(None);
    };

    if v.status != BONDED || v.jailed {
        return Ok(None);
    }

    if v.operator_address != asked.as_bytes() {
        return Ok(None);
    }

    Ok(v.commission
        .and_then(|c| c.commission_rates)
        .and_then(|r| legacy_dec(&r.rate)))
}

/// The fields of the staking module's answer that `read_validator` reads, with the tags of
/// cosmos-sdk v0.53 `staking.proto`; prost skips the others. The wire types are those of the
/// proto's, but the integer and string fields are declared by what is compared: `status` as the
/// 64-bit varint it is compared as (an `int32` would cut a value past 32 bits to a BONDED look),
/// and the two strings as bytes, compared and parsed as bytes (no UTF-8 check of a name that is
/// merely not `asked`'s).
mod wire {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct QueryValidatorResponse {
        #[prost(message, optional, tag = "1")]
        pub validator: Option<Validator>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Validator {
        #[prost(bytes = "vec", tag = "1")]
        pub operator_address: Vec<u8>,
        #[prost(bool, tag = "3")]
        pub jailed: bool,
        #[prost(uint64, tag = "4")]
        pub status: u64,
        #[prost(message, optional, tag = "10")]
        pub commission: Option<Commission>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Commission {
        #[prost(message, optional, tag = "1")]
        pub commission_rates: Option<CommissionRates>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct CommissionRates {
        #[prost(bytes = "vec", tag = "1")]
        pub rate: Vec<u8>,
    }
}

/// A `LegacyDec` as protobuf carries it: the digits of its integer at 18 decimals, `Decimal`'s own
/// scale ("50000000000000000" is 5%).
fn legacy_dec(digits: &[u8]) -> Option<Decimal> {
    if digits.is_empty() {
        return None;
    }

    let mut x = 0u128;
    for d in digits {
        if !d.is_ascii_digit() {
            return None;
        }
        x = x.checked_mul(10)?.checked_add((d - b'0') as u128)?;
    }

    Some(Decimal::new(Uint128::new(x)))
}

/// The error of an answer that is not a validator record (cut, or a field under another wire type).
fn malformed() -> StdError {
    StdError::generic_err("malformed validator answer")
}

/// For the tests' mocked chains (not in the contract's build): the chain's side of the query,
/// encoded by prost from the staking module's own message layout (cosmos-sdk v0.53
/// `staking.proto`), so the reader above is checked against an independent encoder.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use cosmwasm_std::{
        Binary, ContractResult, Decimal, GrpcQuery, QuerierResult, SystemError, SystemResult,
    };
    use prost::Message;

    use super::VALIDATOR_PATH;

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct QueryValidatorRequest {
        #[prost(string, tag = "1")]
        pub validator_addr: String,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct QueryValidatorResponse {
        #[prost(message, optional, tag = "1")]
        pub validator: Option<Validator>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Validator {
        #[prost(string, tag = "1")]
        pub operator_address: String,
        /// A `google.protobuf.Any` on the chain; its bytes here.
        #[prost(bytes = "vec", tag = "2")]
        pub consensus_pubkey: Vec<u8>,
        #[prost(bool, tag = "3")]
        pub jailed: bool,
        #[prost(int32, tag = "4")]
        pub status: i32,
        #[prost(string, tag = "5")]
        pub tokens: String,
        #[prost(string, tag = "6")]
        pub delegator_shares: String,
        #[prost(message, optional, tag = "7")]
        pub description: Option<Description>,
        #[prost(int64, tag = "8")]
        pub unbonding_height: i64,
        #[prost(message, optional, tag = "9")]
        pub unbonding_time: Option<Timestamp>,
        #[prost(message, optional, tag = "10")]
        pub commission: Option<Commission>,
        #[prost(string, tag = "11")]
        pub min_self_delegation: String,
        #[prost(int64, tag = "12")]
        pub unbonding_on_hold_ref_count: i64,
        #[prost(uint64, repeated, tag = "13")]
        pub unbonding_ids: Vec<u64>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Description {
        #[prost(string, tag = "1")]
        pub moniker: String,
        #[prost(string, tag = "2")]
        pub identity: String,
        #[prost(string, tag = "3")]
        pub website: String,
        #[prost(string, tag = "4")]
        pub security_contact: String,
        #[prost(string, tag = "5")]
        pub details: String,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Timestamp {
        #[prost(int64, tag = "1")]
        pub seconds: i64,
        #[prost(int32, tag = "2")]
        pub nanos: i32,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Commission {
        #[prost(message, optional, tag = "1")]
        pub commission_rates: Option<CommissionRates>,
        #[prost(message, optional, tag = "2")]
        pub update_time: Option<Timestamp>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct CommissionRates {
        #[prost(string, tag = "1")]
        pub rate: String,
        #[prost(string, tag = "2")]
        pub max_rate: String,
        #[prost(string, tag = "3")]
        pub max_change_rate: String,
    }

    pub const UNBONDED: i32 = 1;
    pub const UNBONDING: i32 = 2;
    pub const BONDED: i32 = 3;

    /// A validator's record as the chain keeps it: `status`, at `commission`, described like a Hub
    /// validator. A bonded one is not jailed; any other is (the usual way out of the set).
    pub fn record(address: &str, status: i32, commission: Decimal) -> Validator {
        Validator {
            operator_address: address.into(),
            consensus_pubkey: vec![7; 70],
            jailed: status != BONDED,
            status,
            tokens: "1500000000000".into(),
            delegator_shares: "1500000000000000000000000000000".into(),
            description: Some(Description {
                moniker: "a validator".into(),
                identity: "0123456789ABCDEF".into(),
                website: "https://validator.example".into(),
                security_contact: "security@validator.example".into(),
                details: "Secure, reliable staking since genesis.".into(),
            }),
            unbonding_height: if status == BONDED { 0 } else { 389 },
            unbonding_time: Some(Timestamp {
                seconds: 1_760_000_000,
                nanos: 0,
            }),
            commission: Some(Commission {
                commission_rates: Some(CommissionRates {
                    rate: commission.atomics().to_string(),
                    max_rate: "200000000000000000".into(),
                    max_change_rate: "10000000000000000".into(),
                }),
                update_time: Some(Timestamp {
                    seconds: 1_750_000_000,
                    nanos: 5,
                }),
            }),
            min_self_delegation: "1".into(),
            unbonding_on_hold_ref_count: 0,
            unbonding_ids: vec![],
        }
    }

    /// `QueryValidatorResponse`'s bytes.
    pub fn answer(validator: Validator) -> Binary {
        Binary::new(
            QueryValidatorResponse {
                validator: Some(validator),
            }
            .encode_to_vec(),
        )
    }

    /// A gaia ≥ v27.6 node's answer to a contract's gRPC query: any path but the validator's is
    /// refused (the accept-list's words); a validator `chain` doesn't know (it answers its status
    /// and commission), or an address that isn't one, is the staking module's error, redacted.
    /// The address is decoded as the chain's bech32 codec does: an all-uppercase spelling names
    /// the validator of the lowercase one, and the record carries the chain's spelling.
    pub fn serve(
        query: &GrpcQuery,
        chain: impl Fn(&str) -> Option<(i32, Decimal)>,
    ) -> QuerierResult {
        if query.path != VALIDATOR_PATH {
            return refused(&query.path);
        }

        let decoded = |a: String| {
            if a.bytes().any(|b| b.is_ascii_lowercase()) {
                a
            } else {
                a.to_ascii_lowercase()
            }
        };

        let asked = QueryValidatorRequest::decode(query.data.as_slice())
            .ok()
            .map(|r| decoded(r.validator_addr));
        let known = asked.and_then(|a| chain(&a).map(|s| (a, s)));

        SystemResult::Ok(match known {
            Some((address, (status, commission))) => {
                ContractResult::Ok(answer(record(&address, status, commission)))
            }
            None => ContractResult::Err("codespace: undefined, code: 1".into()),
        })
    }

    /// A path off the chain's accept-list (wasmd's `AcceptListGrpcQuerier`).
    pub fn refused(path: &str) -> QuerierResult {
        SystemResult::Err(SystemError::UnsupportedRequest {
            kind: format!("'{path}' path is not allowed from the contract"),
        })
    }

    /// A chain with no gRPC query at all (wasmd's default `RejectGrpcQuerier`).
    pub fn disabled() -> QuerierResult {
        SystemResult::Err(SystemError::UnsupportedRequest {
            kind: "gRPC queries are disabled on this chain".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use cosmwasm_std::testing::MockQuerier;
    use cosmwasm_std::{
        from_json, to_json_binary, AllValidatorsResponse, Querier, QuerierResult, StakingQuery,
    };
    use prost::Message;

    use super::testing::{answer, record, BONDED, UNBONDED, UNBONDING};
    use super::*;

    /// What the chain does with a contract's gRPC query.
    #[derive(Clone, Copy, PartialEq)]
    enum Grpc {
        /// gaia ≥ v27.6: the validator's query is on the accept-list.
        Served,
        /// The path is off the accept-list.
        Refused,
        /// No gRPC query at all (a chain without gRPC).
        Disabled,
        /// The node fails some other way.
        Broken,
    }

    /// A chain's staking module: every validator's status and commission.
    struct Chain {
        validators: BTreeMap<String, (i32, Decimal)>,
        grpc: Grpc,
        /// What it answers for a validator instead of its record, if anything.
        raw: BTreeMap<String, Vec<u8>>,
        asked_one: Cell<u32>,
        refused: Cell<u32>,
        asked_set: Cell<u32>,
    }

    impl Chain {
        /// A chain with these validators, each (address, status, commission in bps), served by gRPC.
        fn new(validators: &[(&str, i32, u64)]) -> Chain {
            Chain {
                validators: validators
                    .iter()
                    .map(|(a, s, bps)| (a.to_string(), (*s, Decimal::bps(*bps))))
                    .collect(),
                grpc: Grpc::Served,
                raw: BTreeMap::new(),
                asked_one: Cell::new(0),
                refused: Cell::new(0),
                asked_set: Cell::new(0),
            }
        }

        /// A reading of `validators` over this chain, one by one (`single`) or by the whole set.
        fn ask(&self, single: bool, validators: &[&str]) -> StdResult<Vec<Option<Decimal>>> {
            let names: Vec<String> = validators.iter().map(|v| v.to_string()).collect();
            ActiveSet {
                querier: QuerierWrapper::new(self),
                single,
                set: None,
            }
            .ask(&names)
        }

        /// (single queries answered, refused, readings of the whole set) since the last call.
        fn counts(&self) -> (u32, u32, u32) {
            (
                self.asked_one.take(),
                self.refused.take(),
                self.asked_set.take(),
            )
        }
    }

    impl Querier for Chain {
        fn raw_query(&self, bin: &[u8]) -> QuerierResult {
            match from_json::<QueryRequest<Empty>>(bin).unwrap() {
                QueryRequest::Grpc(q) => match self.grpc {
                    Grpc::Refused | Grpc::Disabled => {
                        self.refused.set(self.refused.get() + 1);
                        if self.grpc == Grpc::Refused {
                            testing::refused(&q.path)
                        } else {
                            testing::disabled()
                        }
                    }
                    Grpc::Broken => SystemResult::Err(SystemError::Unknown {}),
                    Grpc::Served => {
                        self.asked_one.set(self.asked_one.get() + 1);
                        let asked = testing::QueryValidatorRequest::decode(q.data.as_slice())
                            .unwrap()
                            .validator_addr;
                        match self.raw.get(&asked) {
                            Some(bytes) if q.path == VALIDATOR_PATH => {
                                SystemResult::Ok(ContractResult::Ok(Binary::new(bytes.clone())))
                            }
                            _ => testing::serve(&q, |a| self.validators.get(a).copied()),
                        }
                    }
                },
                // wasmd's `AllValidators`: the bonded validators only.
                QueryRequest::Staking(StakingQuery::AllValidators {}) => {
                    self.asked_set.set(self.asked_set.get() + 1);
                    let bonded = self.validators.iter().filter(|(_, (s, _))| *s == BONDED);
                    let validators = bonded
                        .map(|(a, (_, c))| {
                            Validator::create(
                                a.clone(),
                                *c,
                                Decimal::percent(20),
                                Decimal::percent(1),
                            )
                        })
                        .collect();
                    SystemResult::Ok(ContractResult::Ok(
                        to_json_binary(&AllValidatorsResponse::new(validators)).unwrap(),
                    ))
                }
                other => panic!("unexpected query {other:?}"),
            }
        }
    }

    const A: &str = "cosmosvaloper1aaa";
    const B: &str = "cosmosvaloper1bbb";
    const C: &str = "cosmosvaloper1ccc";

    /// `A` bonded at 5%, `B` unbonding at 7%, `C` unbonded, and a bonded validator at 0%.
    fn chain() -> Chain {
        Chain::new(&[
            (A, BONDED, 500),
            (B, UNBONDING, 700),
            (C, UNBONDED, 0),
            ("cosmosvaloper1ddd", BONDED, 0),
        ])
    }

    #[test]
    fn a_bonded_validator_is_in_with_its_commission() {
        let c = chain();
        assert_eq!(c.ask(true, &[A]).unwrap(), vec![Some(Decimal::percent(5))]);
        assert_eq!(
            c.counts(),
            (1, 0, 0),
            "one query of one validator, the set unread"
        );
        // A commission of 0 is a commission: in the set.
        assert_eq!(
            c.ask(true, &["cosmosvaloper1ddd"]).unwrap(),
            vec![Some(Decimal::zero())]
        );
        // The order asked, each validator alone, twice when asked twice.
        assert_eq!(
            c.ask(true, &["cosmosvaloper1ddd", A, A]).unwrap(),
            vec![
                Some(Decimal::zero()),
                Some(Decimal::percent(5)),
                Some(Decimal::percent(5))
            ]
        );
        assert_eq!(c.counts(), (4, 0, 0));
        assert_eq!(c.ask(true, &[]).unwrap(), vec![]);
        assert_eq!(
            c.counts(),
            (0, 0, 0),
            "nothing asked about, nothing queried"
        );
    }

    #[test]
    fn unbonding_unbonded_and_jailed_validators_are_out() {
        let mut c = chain();
        assert_eq!(c.ask(true, &[B, C]).unwrap(), vec![None, None]);
        // A record that says BONDED and jailed (no cosmos-sdk keeps one): out.
        let mut jailed = record(A, BONDED, Decimal::percent(5));
        jailed.jailed = true;
        c.raw.insert(A.into(), answer(jailed).to_vec());
        // A status this reader doesn't know (0: unspecified; 4): out.
        for (v, status) in [(B, 0), (C, 4)] {
            c.raw.insert(
                v.into(),
                answer(record(v, status, Decimal::percent(5))).to_vec(),
            );
        }
        assert_eq!(c.ask(true, &[A, B, C]).unwrap(), vec![None, None, None]);
        assert_eq!(
            c.counts(),
            (5, 0, 0),
            "none of them made the contract read the set"
        );
    }

    /// The staking module's error (no such validator, an address that isn't one) is an answer
    /// about that validator: out, like the list's, and no fallback (a basket with a deleted
    /// validator would otherwise pay for the whole set at every call).
    #[test]
    fn an_unknown_validator_or_a_malformed_address_is_out_without_a_fallback() {
        let c = chain();
        let long = "x".repeat(300);
        assert_eq!(
            c.ask(
                true,
                &["cosmosvaloper1nobody", "", "not an address", &long, A]
            )
            .unwrap(),
            vec![None, None, None, None, Some(Decimal::percent(5))]
        );
        assert_eq!(c.counts(), (5, 0, 0));
        assert_eq!(
            c.ask(
                false,
                &["cosmosvaloper1nobody", "", "not an address", &long, A]
            )
            .unwrap(),
            vec![None, None, None, None, Some(Decimal::percent(5))]
        );
    }

    /// A chain that refuses the path (it left the accept-list, or the chain serves no gRPC query):
    /// the whole set is read instead, after one refused query, and the answer is the same.
    #[test]
    fn a_refused_path_falls_back_to_the_whole_set() {
        for grpc in [Grpc::Refused, Grpc::Disabled] {
            let mut c = chain();
            let want = c.ask(false, &[A, B, C, "cosmosvaloper1nobody"]).unwrap();
            assert_eq!(want, vec![Some(Decimal::percent(5)), None, None, None]);
            assert_eq!(c.counts(), (0, 0, 1));
            c.grpc = grpc;

            assert_eq!(
                c.ask(true, &[A, B, C, "cosmosvaloper1nobody"]).unwrap(),
                want
            );
            assert_eq!(
                c.counts(),
                (0, 1, 1),
                "one refused query (not one per validator), then the set once"
            );
        }
    }

    /// The whole set alone (after a refusal): read once.
    #[test]
    fn the_whole_set_is_read_once() {
        let c = chain();
        assert_eq!(
            c.ask(false, &[A, B]).unwrap(),
            vec![Some(Decimal::percent(5)), None]
        );
        assert_eq!(c.counts(), (0, 0, 1));
    }

    /// A reading asked again (`ReportJailed`: one validator, then the basket) reads the whole set
    /// once at most, and after a refusal asks no validator alone again.
    #[test]
    fn a_reading_asked_twice_reads_the_set_once() {
        let mut c = chain();
        let asked = |c: &Chain, single: bool| {
            let q = QuerierWrapper::new(c);
            let mut set = ActiveSet {
                querier: q,
                single,
                set: None,
            };
            (
                set.ask(&[B.to_string()]).unwrap(),
                set.ask(&[A.to_string(), B.to_string(), C.to_string()])
                    .unwrap(),
            )
        };
        let want = (vec![None], vec![Some(Decimal::percent(5)), None, None]);
        assert_eq!(asked(&c, true), want);
        assert_eq!(
            c.counts(),
            (4, 0, 0),
            "each validator asked alone, both times"
        );
        assert_eq!(asked(&c, false), want);
        assert_eq!(c.counts(), (0, 0, 1), "the set alone: once for both");
        c.grpc = Grpc::Refused;
        assert_eq!(asked(&c, true), want);
        assert_eq!(
            c.counts(),
            (0, 1, 1),
            "refused: one refused query, the set once, no second attempt"
        );
    }

    /// Any other failure of the query is an error: neither "out" (a validator would be reported
    /// jailed) nor a reason to read the set.
    #[test]
    fn another_failure_of_the_query_is_an_error() {
        let mut c = chain();
        c.grpc = Grpc::Broken;
        assert!(c
            .ask(true, &[A])
            .unwrap_err()
            .to_string()
            .contains("Querier system error"));
        assert_eq!(c.counts(), (0, 0, 0));
    }

    /// The SDK's longest description (moniker 70, identity 3000, website 140, security contact
    /// 140, details 280) and the fields after the commission are skipped.
    #[test]
    fn a_long_description_is_read_through() {
        let mut c = chain();
        let mut v = record(A, BONDED, Decimal::permille(123));
        v.description = Some(testing::Description {
            moniker: "m".repeat(70),
            identity: "i".repeat(3_000),
            website: "w".repeat(140),
            security_contact: "s".repeat(140),
            details: "é".repeat(140),
        });
        v.unbonding_ids = vec![1, u64::MAX, 300];
        v.unbonding_on_hold_ref_count = -1;
        let bytes = answer(v).to_vec();

        assert!(bytes.len() > 3_800);
        c.raw.insert(A.into(), bytes);
        assert_eq!(
            c.ask(true, &[A]).unwrap(),
            vec![Some(Decimal::permille(123))]
        );
    }

    /// An answer cut short is never a bonded validator: an error, at every length.
    #[test]
    fn a_truncated_answer_is_an_error() {
        let full = answer(record(A, BONDED, Decimal::percent(5))).to_vec();
        assert_eq!(read_validator(&full, A).unwrap(), Some(Decimal::percent(5)));
        // No validator in the answer at all: out.
        assert_eq!(read_validator(&[], A).unwrap(), None);
        for len in 1..full.len() {
            assert!(
                read_validator(&full[..len], A).is_err(),
                "{len} of {} bytes",
                full.len()
            );
        }
        let mut c = chain();

        c.raw.insert(A.into(), full[..full.len() - 1].to_vec());
        assert!(c
            .ask(true, &[A, B])
            .unwrap_err()
            .to_string()
            .contains("malformed validator answer"));
        assert_eq!(c.counts(), (1, 0, 0), "an error, not a fallback");
        // The record itself cut at a field's end (a well-formed message without its last fields):
        // out when the status or the rate is missing, never bonded by default.
        let v = record(A, BONDED, Decimal::percent(5)).encode_to_vec();

        let mut ends = vec![];
        let mut rest = &v[..];
        while !rest.is_empty() {
            let key = prost::encoding::decode_varint(&mut rest).unwrap();
            match key & 7 {
                0 => drop(prost::encoding::decode_varint(&mut rest).unwrap()),
                _ => {
                    let len = prost::encoding::decode_varint(&mut rest).unwrap();
                    rest = &rest[len as usize..];
                }
            }
            ends.push((key >> 3, v.len() - rest.len()));
        }
        assert_eq!(
            ends.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
                .into_iter()
                .filter(|n| ![3, 8].contains(n))
                .collect::<Vec<_>>()
        );
        for (n, end) in ends {
            let mut wrapped = vec![0x0a];
            prost::encoding::encode_varint(end as u64, &mut wrapped);
            wrapped.extend_from_slice(&v[..end]);
            assert_eq!(
                read_validator(&wrapped, A).unwrap(),
                (n >= 10).then(|| Decimal::percent(5)),
                "cut after field {n}"
            );
        }
    }

    /// Fields of another wire type, or a rate that isn't a `LegacyDec`'s digits: an error or out.
    #[test]
    fn a_malformed_record_is_never_bonded() {
        let good = record(A, BONDED, Decimal::percent(5));
        let with_rate = |rate: &str| {
            let mut v = good.clone();
            v.commission
                .as_mut()
                .unwrap()
                .commission_rates
                .as_mut()
                .unwrap()
                .rate = rate.into();
            read_validator(&answer(v), A)
        };
        assert_eq!(
            with_rate("50000000000000000").unwrap(),
            Some(Decimal::percent(5))
        );
        assert_eq!(with_rate("0").unwrap(), Some(Decimal::zero()));
        assert_eq!(
            with_rate(&u128::MAX.to_string()).unwrap(),
            Some(Decimal::MAX)
        );
        for bad in [
            "",
            "0.05",
            "-1",
            "+5",
            " 5",
            "5e3",
            "340282366920938463463374607431768211456",
            "٥",
        ] {
            assert_eq!(with_rate(bad).unwrap(), None, "{bad:?}");
        }
        let mut v = good.clone();
        v.commission.as_mut().unwrap().commission_rates = None;
        assert_eq!(read_validator(&answer(v), A).unwrap(), None);
        let mut v = good.clone();
        v.commission = None;
        assert_eq!(read_validator(&answer(v), A).unwrap(), None);
        assert_eq!(
            read_validator(
                &testing::QueryValidatorResponse { validator: None }.encode_to_vec(),
                A
            )
            .unwrap(),
            None
        );
        // `status` as a string, `jailed` as bytes, `commission` as a varint, the validator as a
        // varint, an unknown wire type (3: a group), a varint of 11 bytes.
        let wrap = |record: &[u8]| {
            let mut out = vec![0x0a, record.len() as u8];
            out.extend_from_slice(record);
            out
        };
        for bad in [
            &[0x22, 0x01, b'3'][..],
            &[0x20, 0x03, 0x1a, 0x00],
            &[0x20, 0x03, 0x50, 0x01],
            &[0x20, 0x03, 0x0b],
            &[
                0x20, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01,
            ],
        ] {
            assert!(read_validator(&wrap(bad), A).is_err(), "{bad:?}");
        }
        assert!(read_validator(&[0x08, 0x03], A).is_err());
        // The last occurrence of a field counts (protobuf's rule): BONDED then UNBONDING is out.
        assert_eq!(
            read_validator(&wrap(&[0x20, 0x03, 0x20, 0x02]), A).unwrap(),
            None
        );
    }

    /// The wire rules the reader leans on, from prost: an answer cut anywhere is an error; a read
    /// field under another wire type is an error, in the record and in each message down to the
    /// rate; fields it doesn't read, known or not, of any wire type, are skipped wherever they sit.
    #[test]
    fn prost_decodes_as_the_proto_says() {
        let good = answer(record(A, BONDED, Decimal::percent(5))).to_vec();
        // Truncated: every cut of the whole answer, and a length that runs past its end.
        for len in 1..good.len() {
            assert!(read_validator(&good[..len], A).is_err(), "cut at {len}");
        }
        assert!(read_validator(&[0x0a, 0x7f, 0x08], A).is_err());
        // A wrong wire type on each read field, at each depth: the validator (1) as a varint, and in
        // it the operator address (1) as a varint, jailed (3) as bytes, status (4) as a fixed32,
        // commission (10) as a varint, then in the commission its rates (1), and in these the
        // rate (1), as a varint.
        let lp = |tag: u8, inner: &[u8]| {
            let mut out = vec![tag];
            prost::encoding::encode_varint(inner.len() as u64, &mut out);
            out.extend_from_slice(inner);
            out
        };
        let in_record = |field: &[u8]| lp(0x0a, field);
        let in_rates = |field: &[u8]| in_record(&lp(0x52, &lp(0x0a, field)));
        let in_commission = |field: &[u8]| in_record(&lp(0x52, field));
        for bad in [
            vec![0x08, 0x03],
            in_record(&[0x08, 0x01]),
            in_record(&[0x1a, 0x00]),
            in_record(&[0x25, 0, 0, 0, 0]),
            in_record(&[0x50, 0x01]),
            in_commission(&[0x08, 0x01]),
            in_rates(&[0x08, 0x01]),
        ] {
            assert!(read_validator(&bad, A).is_err(), "{bad:?}");
        }
        // Unknown fields of every wire type, around and inside the record, the commission and the
        // rates, and a known field not read (`tokens`, 5): skipped.
        let skip = [
            0x78, 0x2a, 0x7d, 1, 2, 3, 4, 0x79, 1, 2, 3, 4, 5, 6, 7, 8, 0x7a, 0x02, b'h', b'i',
        ];
        let cat = |parts: &[&[u8]]| parts.concat();
        let rates = cat(&[&skip, &lp(0x0a, b"50000000000000000"), &skip]);
        let commission = cat(&[&skip, &lp(0x0a, &rates), &skip]);
        let v = cat(&[
            &skip,
            &lp(0x0a, A.as_bytes()),
            &lp(0x2a, b"7"),
            &[0x20, 0x03],
            &skip,
            &lp(0x52, &commission),
            &skip,
        ]);
        let out = cat(&[&skip, &lp(0x0a, &v), &skip]);
        assert_eq!(read_validator(&out, A).unwrap(), Some(Decimal::percent(5)));
        // A status past 32 bits is no BONDED (3 + 2^32), and a non-UTF-8 name is only not `asked`'s.
        assert_eq!(
            read_validator(&in_record(&[0x20, 0x83, 0x80, 0x80, 0x80, 0x10]), A).unwrap(),
            None
        );
        assert_eq!(
            read_validator(
                &in_record(&cat(&[&lp(0x0a, &[0xff, 0xfe]), &[0x20, 0x03]])),
                A
            )
            .unwrap(),
            None
        );
        // The answer's own unknown field (3) after the validator.
        let mut more = good.clone();
        more.extend_from_slice(&[0x1a, 0x01, 0x00]);
        assert_eq!(read_validator(&more, A).unwrap(), Some(Decimal::percent(5)));
    }

    /// The two ways of asking agree, on random chains and random questions: the single queries,
    /// the whole set, and the whole set after a refusal give the same answer, validator by
    /// validator, and the same masks under any commission maximum.
    #[test]
    fn the_single_queries_and_the_whole_set_agree() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |k: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % k
        };
        let name = |i: u64| match i % 7 {
            // An address past 127 bytes: the request's length takes two bytes.
            6 => format!("cosmosvaloper1{}{i}", "q".repeat(130)),
            _ => format!("cosmosvaloper1{i:038}"),
        };
        let mut uppercase = 0;
        for round in 0..400 {
            let n = rnd(60);
            let mut c = Chain::new(&[]);
            for i in 0..n {
                let status = [BONDED, BONDED, BONDED, UNBONDING, UNBONDED][rnd(5) as usize];
                // Any 18-decimal rate, 0 and 100% included.
                let rate = match rnd(4) {
                    0 => Decimal::zero(),
                    1 => Decimal::one(),
                    _ => Decimal::new(Uint128::new(rnd(1_000_000_000_000_000_001) as u128)),
                };
                c.validators.insert(name(i), (status, rate));
            }
            // Asked: validators of the chain and strangers, in any order, some twice, some in the
            // all-uppercase spelling the chain decodes to the same validator and never spells back
            // out on both paths, whatever the validator's status.
            let asked: Vec<String> = (0..rnd(55))
                .map(|_| {
                    let v = name(rnd(n + 5));
                    if rnd(5) == 0 {
                        uppercase += 1;
                        v.to_uppercase()
                    } else {
                        v
                    }
                })
                .collect();
            let q = QuerierWrapper::new(&c);
            let single = active_set(&q, &asked).unwrap();
            let set = ActiveSet {
                querier: q,
                single: false,
                set: None,
            }
            .ask(&asked)
            .unwrap();
            assert_eq!(single, set, "round {round}");
            assert_eq!(c.counts(), (asked.len() as u32, 0, 1));
            for (v, found) in asked.iter().zip(&set) {
                assert_eq!(
                    *found,
                    c.validators
                        .get(v)
                        .filter(|(s, _)| *s == BONDED)
                        .map(|(_, r)| *r),
                    "round {round}: {v}"
                );
            }
            c.grpc = [Grpc::Refused, Grpc::Disabled][rnd(2) as usize];
            assert_eq!(
                active_set(&QuerierWrapper::new(&c), &asked).unwrap(),
                set,
                "round {round}: the fallback"
            );
            // (Nothing asked about: nothing queried, on either path.)
            let any = !asked.is_empty() as u32;
            assert_eq!(c.counts(), (0, any, any));
        }
        assert!(uppercase > 1_000, "{uppercase} uppercase names asked");
    }

    /// The chain decodes an all-uppercase bech32 address to the validator of the lowercase one,
    /// and answers its record under its own (lowercase) spelling; the whole set and the contract's
    /// delegations carry that spelling only. The name asked must be the record's, byte for byte:
    /// another spelling is out, as it is for the whole set.
    #[test]
    fn a_spelling_the_chain_does_not_spell_back_is_out() {
        let mut c = chain();
        let upper = A.to_uppercase();
        // The mocked chain does serve the record, BONDED, under the lowercase name.
        let q = GrpcQuery {
            path: VALIDATOR_PATH.into(),
            data: testing::QueryValidatorRequest {
                validator_addr: upper.clone(),
            }
            .encode_to_vec()
            .into(),
        };
        let SystemResult::Ok(ContractResult::Ok(served)) =
            testing::serve(&q, |a| c.validators.get(a).copied())
        else {
            panic!("not served")
        };
        assert_eq!(
            testing::QueryValidatorResponse::decode(served.as_slice())
                .unwrap()
                .validator
                .unwrap(),
            record(A, BONDED, Decimal::percent(5))
        );
        assert_eq!(
            read_validator(&served, A).unwrap(),
            Some(Decimal::percent(5))
        );
        assert_eq!(read_validator(&served, &upper).unwrap(), None);
        // Mixed case is no address for the chain (its error); a prefix or a longer name is another.
        let mixed = "Cosmosvaloper1aaa";
        for single in [true, false] {
            assert_eq!(
                c.ask(
                    single,
                    &[&upper, A, mixed, "cosmosvaloper1aa", "cosmosvaloper1aaaa"]
                )
                .unwrap(),
                vec![None, Some(Decimal::percent(5)), None, None, None],
                "{single}"
            );
        }
        assert_eq!(c.counts(), (5, 0, 1));
        c.grpc = Grpc::Refused;
        assert_eq!(
            c.ask(true, &[&upper, A]).unwrap(),
            vec![None, Some(Decimal::percent(5))]
        );
        // A record without its operator address, or with another's: out.
        let mut v = record(A, BONDED, Decimal::percent(5));
        v.operator_address = String::new();
        assert_eq!(read_validator(&answer(v), A).unwrap(), None);
        assert_eq!(
            read_validator(&answer(record(B, BONDED, Decimal::percent(5))), A).unwrap(),
            None
        );
    }

    /// cosmwasm-std's own mocked chain serves no gRPC query (`UnsupportedRequest`): the fallback
    /// reads its staking module's set.
    #[test]
    fn the_standard_mock_chain_falls_back() {
        let mut q = MockQuerier::<Empty>::new(&[]);
        q.staking.update(
            "uatom",
            &[Validator::create(
                A.into(),
                Decimal::percent(7),
                Decimal::one(),
                Decimal::one(),
            )],
            &[],
        );
        let asked = [A.to_string(), B.to_string()];
        assert_eq!(
            active_set(&QuerierWrapper::new(&q), &asked).unwrap(),
            vec![Some(Decimal::percent(7)), None]
        );
    }

    /// The request is the staking module's `QueryValidatorRequest`, to its path.
    #[test]
    fn the_request_is_the_staking_modules() {
        struct Spy(Cell<Option<GrpcQuery>>);
        impl Querier for Spy {
            fn raw_query(&self, bin: &[u8]) -> QuerierResult {
                match from_json::<QueryRequest<Empty>>(bin).unwrap() {
                    QueryRequest::Grpc(q) => self.0.set(Some(q)),
                    other => panic!("unexpected query {other:?}"),
                }
                SystemResult::Ok(ContractResult::Err("codespace: undefined, code: 1".into()))
            }
        }
        let spy = Spy(Cell::new(None));
        let v = "cosmosvaloper1sjllsnramtg3ewxqwwrwjxfgc4n4ef9u2lcnj0";
        assert_eq!(
            active_set(&QuerierWrapper::new(&spy), &[v.to_string()]).unwrap(),
            vec![None]
        );
        let q = spy.0.take().unwrap();
        assert_eq!(q.path, "/cosmos.staking.v1beta1.Query/Validator");
        assert_eq!(
            q.data.as_slice(),
            testing::QueryValidatorRequest {
                validator_addr: v.into()
            }
            .encode_to_vec()
        );
        assert_eq!(q.data.len(), 2 + 52);
    }

    /// One function reads the active set. No other line of the contract issues the native
    /// `AllValidators` query (typed, or as raw JSON), the staking module's gRPC query, any other
    /// gRPC query, a Stargate one, or the native query of one validator (its commission whatever
    /// its status: not a reading of the active set).
    ///
    /// The liquid gate, the workspace's other crate, makes none of these queries: it never reads
    /// the active set itself, it goes through hATOM.
    ///
    /// What is scanned: every line of every source file of the crate and of the gate but the
    /// comment lines and the test modules (the mocks answer the queries; the gate's are files of
    /// their own, `testing.rs` and `testing_mocks.rs`, declared under `#[cfg(test)]`). A line with
    /// code and a `//` (a string's, a trailing comment's) is scanned whole; a module is cut from
    /// its head to its closing brace, so code after it is scanned.
    #[test]
    fn one_reader_of_the_active_set() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        // The workspace is this crate and the liquid gate.
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(
            manifest.contains("members = [\"contracts/hatom\", \"contracts/liquid-gate\"]"),
            "{manifest}"
        );
        // The gate's test modules, files of their own: left out, once seen declared as tests.
        let gate_lib =
            std::fs::read_to_string(root.join("contracts/liquid-gate/src/lib.rs")).unwrap();
        let gate_tests = ["testing", "testing_mocks"];
        for m in gate_tests {
            assert!(
                gate_lib.contains(&format!("#[cfg(test)]\nmod {m};")),
                "liquid-gate: `{m}` is not a test module"
            );
        }
        let mut files = vec![];
        let mut dirs = vec![
            root.join("contracts/hatom/src"),
            root.join("contracts/liquid-gate/src"),
        ];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs")
                    && !gate_tests
                        .iter()
                        .any(|m| p == root.join(format!("contracts/liquid-gate/src/{m}.rs")))
                {
                    files.push(p);
                }
            }
        }
        assert!(
            files.len() >= 15,
            "the sources were not found: {}",
            files.len()
        );
        // (a needle, the files that may have it and how many times in each).
        let rules: [(&str, &[(&str, usize)]); 10] = [
            // Once each, in `ActiveSet::ask` and the request it sends.
            ("query_all_validators", &[("src/active_set.rs", 1)]),
            ("AllValidators", &[]),
            ("StakingQuery", &[]),
            // The query's JSON name (a raw request): `query_all_validators` has it, nothing else.
            ("all_validators", &[("src/active_set.rs", 1)]),
            ("staking.v1beta1.Query", &[("src/active_set.rs", 1)]),
            ("VALIDATOR_PATH", &[("src/active_set.rs", 2)]),
            ("Grpc", &[("src/active_set.rs", 3)]),
            ("Stargate", &[]),
            // A request sent as bytes: the reader's.
            ("raw_query", &[("src/active_set.rs", 1)]),
            ("query_validator(", &[]),
        ];
        let mut seen = 0;
        for f in &files {
            let rel = f
                .strip_prefix(&root)
                .unwrap()
                .to_str()
                .unwrap()
                .replace('\\', "/");
            let source = std::fs::read_to_string(f).unwrap();
            let (mut code, mut cut, mut test) = (String::new(), false, false);
            for l in source.lines() {
                if cut {
                    cut = l != "}";
                } else if test {
                    assert!(
                        l.contains("mod ") && (l.ends_with('{') || l.ends_with(';')),
                        "{rel}: `{l}` under #[cfg(test)]"
                    );
                    (cut, test) = (l.ends_with('{'), false);
                } else if l == "#[cfg(test)]" || l == "#[cfg(any(test, feature = \"testing\"))]" {
                    test = true;
                } else if !l.trim_start().starts_with("//") {
                    code += l;
                    code += "\n";
                }
            }
            assert!(
                !cut && !test && !code.contains("cfg(test)"),
                "{rel}: a test module the scan cannot cut"
            );
            for (needle, allowed) in rules {
                let found = code.matches(needle).count();
                let may = allowed
                    .iter()
                    .find(|(file, _)| rel == format!("contracts/hatom/{file}"))
                    .map_or(0, |(_, n)| *n);
                assert_eq!(found, may, "{rel}: `{needle}` {found} times (allowed: {may}): the active set is read by active_set::active_set alone");
                seen += found;
            }
        }
        assert_eq!(seen, 9, "every allowed use was found");
    }
}
