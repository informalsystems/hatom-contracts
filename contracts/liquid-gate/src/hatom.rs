//! hATOM, as the gate sees it.
//!
//! - The messages the gate sends are the `hatom` crate's own (a path dependency with its `library`
//!   feature): `ExecuteMsg`, `QueryMsg` and the `BasketEntry` they carry.
//! - The answers it reads (`Config`, `Rate`, `SimulateMintNative`, `SimulateBurn`, and the
//!   `MintResult` / `BurnResult` reply data) are parsed into the gate's own structs below: plain
//!   `Deserialize` (no `deny_unknown_fields`), only the fields the gate uses, with hATOM's names
//!   and types. A field hATOM adds to one of them is ignored, so the two contracts can be upgraded
//!   independently. The tests parse hATOM's own types' JSON into them, as it is and with unknown
//!   fields added (`tests` below).

use cosmwasm_std::{Coin, Uint128, Uint256};
use serde::{Deserialize, Serialize};

pub use hatom::msg::{BasketEntry, ExecuteMsg as HatomExecuteMsg, QueryMsg as HatomQueryMsg};

/// hATOM's `Config` answer: the fields the gate reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct HatomConfig {
    pub denom: String,
    pub paused: bool,
}

/// hATOM's `Rate` answer: the fields the gate reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct RateResponse {
    pub supply: Uint128,
    /// `u` hATOM are worth `⌊u × holders_value / supply⌋` ATOM.
    pub holders_value: Uint256,
}

/// An entry of a simulation's `allocation`. Also in the gate's own `QuoteExit` answer, so it
/// serializes too (as hATOM's).
#[derive(
    Serialize, Deserialize, Clone, Debug, PartialEq, cosmwasm_schema::schemars::JsonSchema,
)]
#[schemars(crate = "cosmwasm_schema::schemars")]
pub struct Allocation {
    pub validator: String,
    pub amount: Uint128,
}

/// hATOM's `SimulateMintNative` answer: the fields the gate reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct MintSimulation {
    pub minted: Uint128,
    pub imbalance_fee: Uint128,
    pub imbalance_rebate: Uint128,
}

/// hATOM's `SimulateBurn` answer: the fields the gate reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct BurnSimulation {
    pub value: Uint128,
    pub imbalance_fee: Uint128,
    pub imbalance_rebate: Uint128,
    pub out: Uint128,
    pub allocation: Vec<Allocation>,
}

/// `data` of a successful `MintFromNative`.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct MintResult {
    pub minted: Uint128,
}

/// `data` of a successful `Burn`: the LSM shares sent to the recipient.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct BurnResult {
    pub shares: Vec<Coin>,
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing_mocks::{hatom_config, tolerant, HATOM};
    use cosmwasm_std::Decimal256;

    fn alloc() -> Vec<hatom::msg::Allocation> {
        vec![hatom::msg::Allocation {
            validator: "val".into(),
            amount: Uint128::new(7),
        }]
    }

    #[test]
    fn hatom_answers_tolerate_new_fields() {
        let c: HatomConfig = tolerant(&hatom_config(true));
        assert_eq!(
            c,
            HatomConfig {
                denom: HATOM.into(),
                paused: true
            }
        );
        let r: RateResponse = tolerant(&hatom::msg::RateResponse {
            exchange_rate: Decimal256::percent(110),
            supply: Uint128::new(100),
            holders_value: Uint256::from(110u128),
        });
        assert_eq!(
            r,
            RateResponse {
                supply: Uint128::new(100),
                holders_value: Uint256::from(110u128)
            }
        );
        let m: MintSimulation = tolerant(&hatom::msg::MintSimulation {
            minted: Uint128::new(1),
            imbalance_fee: Uint128::new(2),
            imbalance_rebate: Uint128::new(3),
            allocation: alloc(),
        });
        assert_eq!(
            m,
            MintSimulation {
                minted: Uint128::new(1),
                imbalance_fee: Uint128::new(2),
                imbalance_rebate: Uint128::new(3)
            }
        );
        let b: BurnSimulation = tolerant(&hatom::msg::BurnSimulation {
            value: Uint128::new(4),
            imbalance_fee: Uint128::new(5),
            imbalance_rebate: Uint128::new(6),
            out: Uint128::new(5),
            allocation: alloc(),
        });
        assert_eq!(
            b,
            BurnSimulation {
                value: Uint128::new(4),
                imbalance_fee: Uint128::new(5),
                imbalance_rebate: Uint128::new(6),
                out: Uint128::new(5),
                allocation: vec![Allocation {
                    validator: "val".into(),
                    amount: Uint128::new(7)
                }]
            }
        );
        let m: MintResult = tolerant(&hatom::msg::MintResult {
            minted: Uint128::new(8),
        });
        assert_eq!(m.minted, Uint128::new(8));
        let shares = vec![Coin::new(9u128, "val/1")];
        let b: BurnResult = tolerant(&hatom::msg::BurnResult {
            shares: shares.clone(),
        });
        assert_eq!(b.shares, shares);
        // The gate's own `Allocation` (in `QuoteExit`) serializes as hATOM's.
        let own = Allocation {
            validator: "val".into(),
            amount: Uint128::new(7),
        };
        assert_eq!(
            serde_json::to_value(own).unwrap(),
            serde_json::to_value(&alloc()[0]).unwrap()
        );
    }
}
