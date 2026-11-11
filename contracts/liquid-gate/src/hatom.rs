//! The hATOM messages the gate uses, from the `hatom` crate itself (a path dependency with its
//! `library` feature): the gate always builds against the real hATOM types.
//!
//! The responses are hATOM's own (`cw_serde`, so `deny_unknown_fields`): a field hATOM adds to a
//! response the gate reads (`Config`, `Rate`, the simulations, `MintResult`, `BurnResult`) needs
//! the gate rebuilt against it.

use cosmwasm_std::{Uint128, Uint256};

pub use hatom::msg::{
    Allocation, BasketEntry, BurnResult, BurnSimulation, ExecuteMsg as HatomExecuteMsg, MintResult,
    MintSimulation, QueryMsg as HatomQueryMsg, RateResponse,
};
/// hATOM's `Config` query answer (the gate reads `denom` and `paused`).
pub use hatom::state::Config as HatomConfig;

/// The ATOM value of hATOM at a `Rate`.
pub trait RateValue {
    /// The ATOM value of `h` hATOM, floored.
    fn value_of(&self, h: Uint128) -> Uint128;
}

impl RateValue for RateResponse {
    fn value_of(&self, h: Uint128) -> Uint128 {
        if self.supply.is_zero() {
            return Uint128::zero();
        }
        let v = Uint256::from(h)
            .checked_mul(self.holders_value)
            .map(|n| n / Uint256::from(self.supply))
            .unwrap_or(Uint256::MAX);
        Uint128::try_from(v).unwrap_or(Uint128::MAX)
    }
}
