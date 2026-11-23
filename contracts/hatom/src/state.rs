//! Storage.

use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Addr, Coin, Timestamp, Uint128, Uint256};
use cw_storage_plus::{Item, Map};

use crate::accrual::Lock;
use crate::math::{ImbalanceLimits, Slot};
use crate::msg::Params;

#[cw_serde]
pub struct Config {
    /// The LST's tokenfactory denom (`factory/{contract}/{subdenom}`), created at instantiate.
    pub denom: String,
    /// The contract's own settings (basket, fee, operators, unpause). Not the wasm admin, which
    /// migrates the code.
    pub admin: Addr,
    /// Proposed by the admin (`TransferAdmin`); becomes the admin when it accepts (`AcceptAdmin`).
    pub pending_admin: Option<Addr>,
    /// The fee on rewards, at each Compound, in bps (at most `msg::MAX_FEE_BPS`).
    pub fee_bps: u32,
    /// Receives the fee, as LST minted at the Compound.
    pub fee_recipient: Addr,
    /// May pause (not unpause).
    pub operators: Vec<Addr>,
    /// Mints, burns, Compound and jail reports are refused while set.
    pub paused: bool,
    pub params: Params,
}

#[cw_serde]
#[derive(Default)]
pub struct ValidatorState {
    pub weight_bps: u32,
    /// Delegated tokens according to the contract's own operations: re-synced to the chain's
    /// delegation at the start of every operation (`valuation::load_op`) and by `AssertInvariants`.
    pub expected: Uint128,
    /// First `ReportJailed` seen while the validator was out of the bonded set: the record exists
    /// while this is set. Cleared once it has stayed bonded for the probation period, when it's
    /// removed, and by basket changes.
    pub jailed_since: Option<Timestamp>,
    /// With a record, an open out-of-set stretch: its first sighting out.
    pub out_since: Option<Timestamp>,
    /// With a record, an open bonded stretch (probation): its first sighting bonded.
    pub seen_bonded_at: Option<Timestamp>,
    /// With a record: the last sighting of the open stretch (out or bonded).
    pub last_seen_at: Option<Timestamp>,
    /// With a record: time out of the bonded set of the closed out stretches (seconds). Removal
    /// once this plus the open one reaches the delay.
    pub out_served_s: u64,
    /// With a record: the removal delay when it opened. Removal and the half-delay pause use the
    /// larger of it and the current delay.
    pub delay_s: u64,
    /// With a record: bonded time of the closed probation stretches (seconds). The record clears
    /// once this plus the open one reaches the probation.
    pub bonded_served_s: u64,
    /// The commission hold's open sighting: the last `Compound` that saw the validator weighted,
    /// bonded and above the commission maximum, until a `Compound` sees it weighted, bonded and at
    /// or under it (that one sets `hold_until` and clears this). While set, rebates are off
    /// (`valuation::hold_end`), however long no `Compound` runs, so a validator back under the
    /// maximum is not paid for the gap its breach left. Kept by jail records and by a `SetBasket`
    /// that keeps the validator; cleared by its removal (`SetBasket` or `ReportJailed`).
    pub above_max_seen_at: Option<Timestamp>,
    /// The commission hold's end, `rebate_cooldown_s` after the first `Compound` that saw the
    /// validator back at or under the maximum: rebates are off before it. Kept and cleared as
    /// `above_max_seen_at`.
    pub hold_until: Option<Timestamp>,
}

#[cw_serde]
pub struct Accounting {
    pub minted: Uint128,
    pub burned: Uint128,
    /// Imbalance penalties collected minus rebates paid; reserved for rebates.
    pub imbalance_budget: Uint128,
    /// Idle bond denom right after the last Compound; anything above it is rewards not yet through
    /// the fee (`U`).
    pub last_idle_after_fees: Uint128,
    /// The last Compound (the start of the next true-up's release window).
    pub last_compound: Timestamp,
    /// Rebates are off until then (the cooldown after a basket change or a jail removal).
    pub rebates_paused_until: Timestamp,
    /// The locked surplus of true-ups.
    pub lock: Lock,
}

/// The pre-deposit state of one `MintFromLsm`, written once: the deposit is priced once, at its
/// last redeem reply.
#[cw_serde]
pub struct PendingMint {
    pub recipient: Addr,
    pub holders_value: Uint256,
    pub supply: Uint128,
    pub slots: Vec<Slot>,
    pub limits: ImbalanceLimits,
    /// The caller's `min_out`, checked when the deposit is priced.
    pub min_out: Option<Uint128>,
}

/// What the redeem replies of one `MintFromLsm` received so far: (basket index, tokens).
#[cw_serde]
pub struct PendingRedeemed {
    pub remaining: u32,
    pub received: Vec<(u32, Uint128)>,
}

pub const CONFIG: Item<Config> = Item::new("config");
pub const BASKET: Map<&str, ValidatorState> = Map::new("basket");
pub const ACCOUNTING: Item<Accounting> = Item::new("accounting");
/// Set by every operation's `execute`, cleared by its `AssertInvariants`: no operation starts on
/// this contract in between. Defence in depth: CosmWasm runs a message's whole tree before the
/// next one, so this only matters if a chain hook or a bug ever lets something in between.
pub const OP_GUARD: Item<()> = Item::new("op_guard");
pub const PENDING_MINT: Item<PendingMint> = Item::new("pending_mint");
pub const PENDING_REDEEMED: Item<PendingRedeemed> = Item::new("pending_redeemed");
/// LSM shares paid out by the burn in progress; returned as `data`, cleared by `AssertInvariants`.
pub const BURN_OUT: Item<Vec<Coin>> = Item::new("burn_out");
/// The LSM shares of each validator the `MintFromLsm` in progress redeemed; read and cleared by
/// `AssertInvariants` (each widens that validator's upward rounding tolerance by 1).
pub const REDEEMS: Map<&str, u32> = Map::new("redeems");
