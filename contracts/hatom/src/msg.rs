//! The contract's interface.

use cosmwasm_schema::{cw_serde, QueryResponses};
use cosmwasm_std::{Coin, Decimal, Decimal256, Timestamp, Uint128, Uint256};

use crate::error::ContractError;
use crate::math::BPS;

/// The highest `fee_bps` the admin can set: half of the rewards. Far above any LST's fee, so no
/// fee the admin may want needs a migration; and a bound on what a compromised admin key can take:
/// half of the rewards from then on (the fee only ever takes from rewards, never from the stake).
pub const MAX_FEE_BPS: u32 = 5_000;
/// The least `initial_deposit`: 1 ATOM, minted at instantiate to the contract itself, where it
/// stays for good (dead shares: no first depositor can set the rate).
pub const MIN_INITIAL_DEPOSIT: u128 = 1_000_000;
/// The most validators a burn takes from, and a fan-out's maximum (`Params::max_legs`): each leg is
/// a `MsgTokenizeShares`, which costs a lot of gas: 50 legs fit in a Hub block.
pub const MAX_FANOUT_LEGS: u32 = 50;

#[cw_serde]
pub struct BasketEntry {
    pub validator: String,
    /// Target weight in bps. Weights of a basket sum to 10 000.
    pub weight_bps: u32,
}

#[cw_serde]
#[derive(Copy)]
pub struct ImbalanceParams {
    /// The imbalance score's steepness (`math::imbalance`), at most 10.
    pub lambda: Decimal256,
    /// Entries whose exact imbalance fee exceeds this share of their amount are refused (at most
    /// 2,000). Exits are never refused for it (`quote::plan_exit`).
    pub max_fee_bps: u32,
    /// The largest rebate, as a share of an operation's amount (at most 500).
    pub max_rebate_bps: u32,
    /// The budget kept for rebates, as a share of the delegations (at most 1,000): any budget
    /// above it is the holders'.
    pub budget_cap_bps: u32,
}

/// The settings, fixed at instantiate (a migration can change them).
#[cw_serde]
#[derive(Copy)]
pub struct Params {
    /// Basket validators may not charge more commission than this when a basket is set; no mint,
    /// LSM deposit or Compound adds stake to one above it, and rebates are off while a weighted
    /// one is above it and, once a Compound has seen it there, until `rebate_cooldown_s` after the
    /// first Compound that sees it back at or under it (the commission hold). At most 50%.
    pub max_validator_commission: Decimal,
    /// An optional cap on the basket's size. Every entry must be bonded when a basket is set, so a
    /// basket is never larger than the active set anyway.
    pub max_basket_size: Option<u32>,
    pub imbalance: ImbalanceParams,
    /// Rebates are off for this long after a basket change or a jail removal, and after the first
    /// Compound that sees a weighted validator back at or under the commission maximum once a
    /// Compound has seen it above (the commission hold; at most 30 days).
    pub rebate_cooldown_s: u64,
    /// A copy of the Hub's unbonding time, set by hand since contracts can't read the staking
    /// params: a jailed validator is removed after a third of it out of the bonded set. The wasm
    /// admin keeps it in sync by a migration when a governance change to the Hub's unbonding time
    /// passes; until then the delay is too short if the unbonding time grew, too long if it
    /// shrank. 1 s to 60 days.
    pub unbonding_time_s: u64,
    /// The least time a true-up is released over (`compound::release_s`): 1 hour to 1 day.
    pub release_floor_s: u64,
    /// The fan-out of a default mint, burn and Compound delegation: 1 to `max_legs`.
    pub default_legs: u32,
    /// A caller's `max_legs` is held under this: 1 to `MAX_FANOUT_LEGS`.
    pub max_legs: u32,
}

impl Params {
    /// Checks every param against its bound (SPEC §2); the first one out of bounds is the
    /// `InvalidParams` error.
    pub fn validate(&self) -> Result<(), ContractError> {
        let i = &self.imbalance;
        let checks: [(bool, &'static str); 10] = [
            (
                self.max_validator_commission <= Decimal::percent(50),
                "max_validator_commission above 50%",
            ),
            (self.max_basket_size != Some(0), "max_basket_size of 0"),
            (i.lambda <= Decimal256::percent(1_000), "lambda above 10"),
            (i.max_fee_bps <= 2_000, "imbalance.max_fee_bps above 2000"),
            (
                i.max_rebate_bps <= 500,
                "imbalance.max_rebate_bps above 500",
            ),
            (
                i.budget_cap_bps <= 1_000,
                "imbalance.budget_cap_bps above 1000",
            ),
            (
                self.rebate_cooldown_s <= 30 * 86_400,
                "rebate_cooldown_s above 30 days",
            ),
            (
                (1..=60 * 86_400).contains(&self.unbonding_time_s),
                "unbonding_time_s outside 1 s to 60 days",
            ),
            (
                (3_600..=86_400).contains(&self.release_floor_s),
                "release_floor_s outside 1 hour to 1 day",
            ),
            (
                (1..=MAX_FANOUT_LEGS).contains(&self.max_legs)
                    && (1..=self.max_legs).contains(&self.default_legs),
                "legs outside 1 <= default_legs <= max_legs <= 50",
            ),
        ];
        match checks.into_iter().find(|(ok, _)| !ok) {
            Some((_, why)) => Err(ContractError::InvalidParams(why)),
            None => Ok(()),
        }
    }

    /// How long a reported validator must stay out of the bonded set before it can be removed.
    pub fn jail_removal_delay_s(&self) -> u64 {
        self.unbonding_time_s / 3
    }

    /// How long a reported validator must stay bonded again before its record is cleared (and
    /// a later jail starts a fresh clock): as long as the removal delay, so a validator that
    /// keeps leaving the set is out at most about half the time without being removed.
    pub fn jail_probation_s(&self) -> u64 {
        self.jail_removal_delay_s()
    }

    /// At most this much of the time between two sightings is counted (6 hours on the Hub): the
    /// validator may have switched at any moment in between. A bot sighting every few blocks
    /// makes the count exact; a daily-only one still loses at most this per switch.
    pub fn jail_unsighted_cap_s(&self) -> u64 {
        (self.jail_removal_delay_s() / 28).max(1)
    }
}

/// Checks that `fee_bps` is at most `MAX_FEE_BPS` and at most `BPS`.
pub fn check_fee(fee_bps: u32) -> Result<(), ContractError> {
    if fee_bps > MAX_FEE_BPS.min(BPS) {
        return Err(ContractError::FeeTooHigh { max: MAX_FEE_BPS });
    }
    Ok(())
}

/// Sent with the bond denom: the denom creation fee (tokenfactory's, paid by the contract from
/// these funds) plus `initial_deposit`.
#[cw_serde]
pub struct InstantiateMsg {
    pub admin: String,
    /// The LST's denom is `factory/{this contract}/{subdenom}`.
    pub subdenom: String,
    /// The denom's metadata: its display unit is `subdenom`, with 6 decimals.
    pub name: String,
    pub symbol: String,
    pub description: String,
    pub basket: Vec<BasketEntry>,
    pub fee_bps: u32,
    pub fee_recipient: String,
    pub operators: Vec<String>,
    pub params: Params,
    /// Delegated over the basket and minted 1:1 to the contract itself, for good (at least
    /// `MIN_INITIAL_DEPOSIT`).
    pub initial_deposit: Uint128,
}

#[cw_serde]
pub enum ExecuteMsg {
    /// Delegate the bond denom sent in `funds` and mint LST to `recipient` (default: sender).
    /// Default: over the `default_legs` most under-weight bonded validators (or `max_legs`, up to
    /// `Params::max_legs`), or all to `validator`.
    MintFromNative {
        validator: Option<String>,
        recipient: Option<String>,
        max_legs: Option<u32>,
        /// The least LST minted to the recipient, else `BelowMinimum`.
        min_out: Option<Uint128>,
    },
    /// Redeem the LSM shares sent in `funds` into native delegations and mint LST.
    MintFromLsm {
        recipient: Option<String>,
        /// The least LST minted to the recipient, else `BelowMinimum`.
        min_out: Option<Uint128>,
    },
    /// Burn the LST sent in `funds` and receive LSM shares (then redeem them natively).
    /// Default: from the most over-weight validators, `default_legs` of them (more only if they
    /// can't cover the amount, or the imbalance fee would be above its limit), or `max_legs`.
    Burn {
        recipient: Option<String>,
        /// The owner of the tokenize-share records of the shares paid out (`None`: the
        /// recipient). The chain pays the staking rewards the shares earn, until and at their
        /// redeem, to the record's owner and not to the shares' holder: a caller that passes the
        /// shares on names who they end with.
        share_owner: Option<String>,
        /// The default plan's fan-out. Ignored with a `split`.
        max_legs: Option<u32>,
        /// The caller's split: the share of the payout that leaves through each validator, in bps
        /// summing to 10 000 (1 to 50 validators of the basket, each once). The contract works out
        /// the fair payout at execution and takes it in these shares; the exact imbalance fee is
        /// charged and never refuses the burn (`min_out` is the guard). It fails if a validator
        /// lacks the stake for its share. `None`: the contract's default plan.
        split: Option<Vec<BasketEntry>>,
        /// The least bond-denom value of the shares paid out, else `BelowMinimum`.
        min_out: Option<Uint128>,
    },
    /// Anyone, at any time: read every validator's pending rewards exactly, take the fee on them,
    /// claim them all and delegate them to the `default_legs` most under-weight bonded validators.
    Compound {},
    /// Internal: appended as the last message of every operation.
    AssertInvariants {
        value_before: Uint256,
        supply_before: Uint128,
        /// The holders' idle bond denom at the operation's start (its own funds excluded): the
        /// idle increase is what its delegation changes auto-claimed. `None`: a Compound, which
        /// counted its claims itself.
        idle_before: Option<Uint128>,
    },
    /// Anyone: report a sighting of a basket validator in or out of the bonded set.
    ReportJailed { validator: String },
    /// Anyone: send the contract's whole balance of `denom` to the fee recipient, for tokens sent
    /// to it by mistake. Never the bond denom or the LST's own denom.
    Sweep { denom: String },

    // ---- The admin.
    /// Replace the basket: validated (bonded, commission, weights, size); rebates off for the
    /// cooldown. Validators left out keep their stake at weight 0 until burns drain it.
    SetBasket { basket: Vec<BasketEntry> },
    /// At once (up to `MAX_FEE_BPS`): the idle rewards not yet through the fee are charged the old
    /// fee first, to the old recipient, so the rate doesn't move; the new fee applies to the
    /// rewards read from then on.
    SetFee { fee_bps: u32, fee_recipient: String },
    /// Replace the operators (who may pause).
    SetOperators { operators: Vec<String> },
    /// Propose a new admin; it takes over when it sends `AcceptAdmin`. Replaces a pending one.
    TransferAdmin { admin: String },
    /// The pending admin only.
    AcceptAdmin {},
    /// The admin or an operator: refuse mints, burns, Compound and jail reports.
    Pause {},
    /// The admin only.
    Unpause {},
}

#[cw_serde]
#[derive(QueryResponses)]
pub enum QueryMsg {
    #[returns(crate::state::Config)]
    Config {},
    /// Every validator with its weight, delegation and jail record. Storage and one
    /// `AllDelegations`.
    #[returns(BasketResponse)]
    Basket {},
    /// `State` includes the effective rebate pause, which asks the chain about each validator.
    #[returns(StateResponse)]
    State {},
    /// Just the exchange rate and supply: no query of the validators.
    #[returns(RateResponse)]
    Rate {},
    /// What `MintFromNative` would mint for `amount` of bond denom.
    #[returns(MintSimulation)]
    SimulateMintNative {
        amount: Uint128,
        validator: Option<String>,
        max_legs: Option<u32>,
    },
    /// What one `MintFromLsm` would mint for these shares (per validator, bond-denom value),
    /// priced once as the deposit is (quote one unit less per share: a share can redeem one unit
    /// short).
    #[returns(MintSimulation)]
    SimulateDeposit { shares: Vec<Allocation> },
    /// What `Burn` would pay out for `amount` LST.
    #[returns(BurnSimulation)]
    SimulateBurn {
        amount: Uint128,
        max_legs: Option<u32>,
        split: Option<Vec<BasketEntry>>,
    },
}

#[cw_serde]
pub struct MigrateMsg {}

#[cw_serde]
pub struct JailRecord {
    pub jailed_since: Timestamp,
    pub last_seen_at: Option<Timestamp>,
    /// Accumulated time out of the bonded set, as sighted.
    pub out_served_s: u64,
    /// Accumulated bonded time on probation, as sighted.
    pub bonded_served_s: u64,
    /// With an open bonded stretch: its first sighting bonded.
    pub seen_bonded_at: Option<Timestamp>,
    /// The removal delay in force for this record.
    pub delay_s: u64,
    /// With an open out-of-set stretch: when a report removes it if it stays out.
    pub removable_at: Option<Timestamp>,
    /// With an open bonded stretch: when a report clears the record if it stays bonded.
    pub clears_at: Option<Timestamp>,
}

#[cw_serde]
pub struct BasketValidator {
    pub validator: String,
    /// 0: being removed (burns drain it first, mints skip it).
    pub weight_bps: u32,
    /// Actual native delegation (tokens).
    pub delegated: Uint128,
    /// What the contract's own accounting expects: the delegation at the end of the last
    /// operation. A difference since is the chain's (rounding dust above, a slash below), re-synced
    /// at the start of the next operation.
    pub expected: Uint128,
    /// Set by `ReportJailed` while the validator is reported out of the bonded set, kept through
    /// probation.
    pub jail: Option<JailRecord>,
    /// The commission hold's open sighting: the last Compound that saw it weighted and above the
    /// commission maximum, until a Compound sees it back at or under it. Rebates are off while
    /// it is set.
    pub above_max_seen_at: Option<Timestamp>,
    /// The commission hold's end: `rebate_cooldown_s` after the first Compound that saw it back
    /// at or under the maximum (rebates off before it; may be past).
    pub hold_until: Option<Timestamp>,
}

#[cw_serde]
pub struct BasketResponse {
    pub validators: Vec<BasketValidator>,
}

#[cw_serde]
pub struct RateResponse {
    /// Bond denom per LST, as in `StateResponse`.
    pub exchange_rate: Decimal256,
    pub supply: Uint128,
    /// The rate's numerator: `u` LST are worth `⌊u × holders_value / supply⌋`.
    pub holders_value: Uint256,
}

#[cw_serde]
pub struct StateResponse {
    pub bond_denom: String,
    pub supply: Uint128,
    /// Value owned by LST holders, in bond denom: net of the fee not yet taken, of the imbalance
    /// budget and of the locked surplus.
    pub holders_value: Uint256,
    /// Bond denom per LST.
    pub exchange_rate: Decimal256,
    pub delegated: Uint128,
    /// The holders' idle bond denom.
    pub idle: Uint128,
    /// Idle bond denom that arrived as auto-claimed rewards and hasn't been through the fee yet.
    pub unfeed: Uint128,
    pub imbalance_budget: Uint128,
    /// The locked surplus still to be released (`Lk(now)`).
    pub locked: Uint128,
    pub minted: Uint128,
    pub burned: Uint128,
    pub last_compound: Timestamp,
    /// End of the rebate cooldown after the last basket change (admin or jail removal).
    pub rebates_paused_until: Timestamp,
    /// A commission hold is open: a Compound saw a weighted validator above the commission
    /// maximum and none has seen it back at or under it yet. Rebates are off until the cooldown
    /// after that one (no end known yet).
    pub commission_hold_open: bool,
    /// With no hold open, the end of the commission hold running now: `rebate_cooldown_s` after
    /// the first Compound that saw a weighted validator back at or under the maximum (the latest
    /// of them). None when no hold is open or running (never a past end).
    pub commission_hold_until: Option<Timestamp>,
    /// Whether rebates are off now: during that cooldown or that hold, while any basket validator
    /// with a weight is out of the bonded set (reported or not) or above the commission maximum,
    /// or a jail record has served half the removal delay.
    pub rebates_paused: bool,
    pub paused: bool,
}

#[cw_serde]
pub struct Allocation {
    pub validator: String,
    pub amount: Uint128,
}

#[cw_serde]
pub struct MintSimulation {
    pub minted: Uint128,
    pub imbalance_fee: Uint128,
    pub imbalance_rebate: Uint128,
    pub allocation: Vec<Allocation>,
}

#[cw_serde]
pub struct BurnSimulation {
    /// The LST's value at the rate.
    pub value: Uint128,
    pub imbalance_fee: Uint128,
    pub imbalance_rebate: Uint128,
    /// Bond-denom value of the LSM shares paid out.
    pub out: Uint128,
    pub allocation: Vec<Allocation>,
}

/// `data` of a successful mint: LST minted to the recipient.
#[cw_serde]
pub struct MintResult {
    pub minted: Uint128,
}

/// `data` of a successful burn: the LSM shares sent to the recipient.
#[cw_serde]
pub struct BurnResult {
    pub shares: Vec<Coin>,
}
