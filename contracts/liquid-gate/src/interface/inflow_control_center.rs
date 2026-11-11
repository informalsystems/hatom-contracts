//! The Inflow control center, as the gate sees it: the messages it sends, a subset of hydro
//! `8a61041` `packages/interface/src/inflow_control_center.rs` (see the module above), vendored as
//! is; the answers it reads, the gate's own structs (plain `Deserialize`, only the fields it uses,
//! the control center's names and types; a field added later is ignored). hydro's full answers are
//! kept, for the tests only, in `vendored`.

use cosmwasm_schema::cw_serde;
use cosmwasm_std::Uint128;
use serde::Deserialize;

/// The control center's `QueryMsg`: the variants the gate sends.
#[cw_serde]
pub enum QueryMsg {
    /// Returns `ConfigResponse`.
    Config {},

    /// Returns `PoolInfoResponse`.
    PoolInfo {},
}

/// The control center's `Config` answer: the fields the gate reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct ConfigResponse {
    pub config: Config,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    /// Maximum number of tokens that can be deposited into the vault, denominated in base tokens (e.g. ATOM).
    pub deposit_cap: Uint128,
}

/// The control center's `PoolInfo` answer (also the vault's `ControlCenterPoolInfo`).
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct PoolInfoResponse {
    pub total_pool_value: Uint128,
    pub total_shares_issued: Uint128,
}

/// hydro `8a61041`'s full answers, as the control center sends them: the mocks answer with them.
#[cfg(test)]
pub mod vendored {
    use cosmwasm_schema::cw_serde;
    use cosmwasm_std::Uint128;

    #[cw_serde]
    pub struct Config {
        /// Maximum number of tokens that can be deposited into the vault, denominated in base tokens (e.g. ATOM).
        pub deposit_cap: Uint128,
    }

    #[cw_serde]
    pub struct ConfigResponse {
        pub config: Config,
    }

    #[cw_serde]
    pub struct PoolInfoResponse {
        pub total_pool_value: Uint128,
        pub total_shares_issued: Uint128,
    }
}
