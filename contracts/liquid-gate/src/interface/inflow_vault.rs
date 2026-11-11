//! The Inflow vault, as the gate sees it.
//!
//! - The messages the gate sends: a subset of hydro `8a61041`
//!   `packages/interface/src/inflow_vault.rs` (see the module above), vendored as is.
//! - The answers it reads: the gate's own structs, plain `Deserialize` (no
//!   `deny_unknown_fields`), only the fields the gate uses, with the vault's names and types; a
//!   field the vault adds is ignored. `SharesEquivalentValue`, `AvailableForDeployment` and
//!   `DryRunDeposit` answer a bare `Uint128` (a JSON string). hydro's full answers are kept, for
//!   the tests only, in `vendored`.

use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Addr, Uint128};
use serde::Deserialize;

/// The vault's `ExecuteMsg`: the variants the gate sends.
#[cw_serde]
pub enum ExecuteMsg {
    Deposit { on_behalf_of: Option<String> },
    Withdraw { on_behalf_of: Option<String> },
}

/// The vault's `QueryMsg`: the variants the gate sends.
#[cw_serde]
pub enum QueryMsg {
    /// Returns `ConfigResponse`.
    Config {},

    /// Returns `Uint128`.
    SharesEquivalentValue { shares: Uint128 },

    /// Returns the number of tokens that are available for deployment,
    /// considering the amount required for any pending withdrawals.
    /// Returns `Uint128`.
    AvailableForDeployment {},

    /// Returns `WithdrawalQueueInfoResponse`.
    WithdrawalQueueInfo {},

    /// Returns the pool info of the Control Center contract
    /// (`super::inflow_control_center::PoolInfoResponse`).
    ControlCenterPoolInfo {},

    /// Simulates a deposit and returns the number of vault shares that would be
    /// minted for the given amount of the deposit token, without executing it.
    /// Note: this query does not enforce the deposit cap. It will return a share
    /// amount even if the deposit would be rejected due to the cap being reached.
    /// Returns `Uint128`.
    DryRunDeposit { amount: Uint128 },
}

/// The vault's `Config` answer: the fields the gate reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct ConfigResponse {
    pub config: Config,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    /// Token denom that users can deposit into the vault.
    pub deposit_denom: String,
    /// Denom of the vault shares token that is issued to users when they deposit tokens into the vault.
    pub vault_shares_denom: String,
    /// Address of the Control Center contract.
    pub control_center_contract: Addr,
}

/// The vault's `WithdrawalQueueInfo` answer: the fields the gate reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct WithdrawalQueueInfoResponse {
    pub info: WithdrawalQueueInfo,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct WithdrawalQueueInfo {
    // Sum of `amount_to_receive` fields of all withdrawal entries from the withdrawal queue
    // for which the funds have not been provided yet.
    pub non_funded_withdrawal_amount: Uint128,
}

/// hydro `8a61041`'s full answers, as the vault sends them: the mocks answer with them.
#[cfg(test)]
pub mod vendored {
    use cosmwasm_schema::cw_serde;
    use cosmwasm_std::{Addr, Uint128};

    #[cw_serde]
    pub struct Config {
        /// Token denom that users can deposit into the vault.
        pub deposit_denom: String,
        /// Denom of the vault shares token that is issued to users when they deposit tokens into the vault.
        pub vault_shares_denom: String,
        /// Address of the Control Center contract.
        pub control_center_contract: Addr,
        /// Address of the token info provider contract used to obtain the ratio of the
        /// deposit token to the base token. If None, then the deposit token is the base token.
        pub token_info_provider_contract: Option<Addr>,
        /// Maximum number of pending withdrawal requests allowed per user.
        pub max_withdrawals_per_user: u64,
    }

    #[cw_serde]
    pub struct WithdrawalQueueInfo {
        // Total shares burned for all withdrawals currently in the withdrawal queue.
        pub total_shares_burned: Uint128,
        // Total amount to be withdrawn for all withdrawal entries currently in the withdrawal queue.
        // Sum of all `amount_to_receive` fields in all withdrawal entries, regardless of whether the
        // funds for payouts have been provided to the smart contract or not.
        pub total_withdrawal_amount: Uint128,
        // Sum of `amount_to_receive` fields of all withdrawal entries from the withdrawal queue
        // for which the funds have not been provided yet.
        pub non_funded_withdrawal_amount: Uint128,
    }

    #[cw_serde]
    pub struct ConfigResponse {
        pub config: Config,
    }

    #[cw_serde]
    pub struct WithdrawalQueueInfoResponse {
        pub info: WithdrawalQueueInfo,
    }
}
