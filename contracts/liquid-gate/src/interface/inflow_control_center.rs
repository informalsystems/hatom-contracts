//! A subset of hydro `8a61041` `packages/interface/src/inflow_control_center.rs` (see the module
//! above).

use cosmwasm_schema::cw_serde;
use cosmwasm_std::Uint128;

#[cw_serde]
pub struct Config {
    /// Maximum number of tokens that can be deposited into the vault, denominated in base tokens (e.g. ATOM).
    pub deposit_cap: Uint128,
}

/// The control center's `QueryMsg`: the variants the gate sends.
#[cw_serde]
pub enum QueryMsg {
    /// Returns `ConfigResponse`.
    Config {},

    /// Returns `PoolInfoResponse`.
    PoolInfo {},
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
