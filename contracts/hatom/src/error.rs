//! The contract's errors (the pricing and valuation code returns them too, so a simulation fails
//! exactly as the execution would).

use cosmwasm_std::{OverflowError, StdError, Uint128};
use cw_utils::PaymentError;
use thiserror::Error;

#[derive(Error, Debug, PartialEq)]
pub enum ContractError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("{0}")]
    Payment(#[from] PaymentError),

    #[error("{0}")]
    Overflow(#[from] OverflowError),

    #[error("unauthorized")]
    Unauthorized {},

    #[error("the contract is paused")]
    Paused {},

    #[error("validator {0} is not in the basket")]
    NotInBasket(String),

    #[error("validator {0} is not bonded, or above the commission maximum")]
    NotBonded(String),

    #[error("no basket validator can take new stake (each is out of the bonded set or above the commission maximum): the admin must set a new basket")]
    NoMintTarget {},

    #[error("validator {0} commission is above the maximum")]
    CommissionTooHigh(String),

    #[error("invalid basket: {0}")]
    InvalidBasket(String),

    #[error("invalid params: {0}")]
    InvalidParams(&'static str),

    #[error("fee above the maximum ({max} bps)")]
    FeeTooHigh { max: u32 },

    #[error("amount too small")]
    AmountTooSmall {},

    #[error("imbalance fee {fee_bps} bps is above the {max_bps} bps limit: use a smaller amount")]
    ImbalanceTooHigh { fee_bps: u32, max_bps: u32 },

    #[error("not enough stake with the eligible validators: {needed} needed, {available} available. Use a smaller amount or another validator")]
    InsufficientDelegation { needed: Uint128, available: Uint128 },

    #[error("validator {validator} holds {available}, its share of the payout needs {needed}: use a smaller amount or another split")]
    InsufficientLeg {
        validator: String,
        needed: Uint128,
        available: Uint128,
    },

    #[error("invalid split: {0}")]
    InvalidSplit(&'static str),

    #[error("{got} is below the minimum asked ({min})")]
    BelowMinimum { got: Uint128, min: Uint128 },

    #[error("burn fee did not converge")]
    FeeDidNotConverge {},

    #[error("validator {0} is bonded and has no jail report to clear")]
    NotJailed(String),

    #[error("validator {0} is the last one with a weight: the admin must set a new basket")]
    LastWeightedValidator(String),

    #[error("another operation on this contract is in progress")]
    OpInProgress {},

    #[error("invariant violated: {0}")]
    Invariant(String),
}
